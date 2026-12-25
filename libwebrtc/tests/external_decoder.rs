// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Sends pre-encoded H.264 between two peer connections and checks what an application-supplied
//! decoder sees and what reaches the video stream.
//!
//! The clips in `data` are one GOP each (30 frames, no B-frames, Annex B), made with:
//! `ffmpeg -f lavfi -i testsrc=size=320x240:rate=30 -frames:v 30 -pix_fmt yuv420p -c:v libx264
//! -profile:v baseline -level 3.1 -x264-params
//! keyint=30:min-keyint=30:scenecut=0:bframes=0:aud=1:slices=1:sliced-threads=0:crf=38
//! -bsf:v filter_units=remove_types=6 -f h264 320x240.h264`

#![cfg(not(target_arch = "wasm32"))]

use std::{
    any::Any,
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

use libwebrtc::{
    external_decoder::{
        set_h264_decoder_factory, ExternalDecodeError, ExternalFrame, ExternalUnit,
        ExternalVideoDecoder,
    },
    peer_connection_factory::native::PeerConnectionFactoryExt,
    prelude::*,
    video_frame::{native::VideoFrameBufferExt, EncodedFrameType, EncodedVideoCodec},
    video_source::native::NativeVideoSource,
    video_stream::native::{NativeVideoStream, NativeVideoStreamOptions},
};
use tokio::{
    sync::{mpsc, Mutex, MutexGuard},
    task::JoinHandle,
    time::{interval, timeout, MissedTickBehavior},
};
use tokio_stream::StreamExt;

const FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_INTERVAL: Duration = Duration::from_millis(33);
const NO_FACTORY_CHILD: &str = "LK_TEST_NO_FACTORY_CHILD";

/// The decoder factory is process-wide, so the tests take turns.
static TURN: Mutex<()> = Mutex::const_new(());

async fn take_turn() -> MutexGuard<'static, ()> {
    let _ = env_logger::builder().is_test(true).try_init();
    TURN.lock().await
}

#[derive(Clone, Copy)]
struct Clip {
    name: &'static str,
    width: u32,
    height: u32,
    data: &'static [u8],
}

const SMALL: Clip =
    Clip { name: "small", width: 320, height: 240, data: include_bytes!("data/320x240.h264") };
const LARGE: Clip =
    Clip { name: "large", width: 640, height: 360, data: include_bytes!("data/640x360.h264") };

impl Clip {
    /// Splits the clip at its access unit delimiters.
    fn access_units(&self) -> Vec<&'static [u8]> {
        const DELIMITER: &[u8] = &[0, 0, 0, 1, 9];
        let mut starts: Vec<usize> = self
            .data
            .windows(DELIMITER.len())
            .enumerate()
            .filter_map(|(at, bytes)| (bytes == DELIMITER).then_some(at))
            .collect();
        assert_eq!(starts.len(), 30, "unexpected clip layout");
        starts.push(self.data.len());
        starts.windows(2).map(|range| &self.data[range[0]..range[1]]).collect()
    }
}

/// Plays a clip in a loop and restarts it whenever a keyframe is requested.
struct Player {
    keyframe_requests: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Player {
    fn start(source: NativeVideoSource, clip: Clip) -> Self {
        let keyframe_requests = Arc::new(AtomicUsize::new(0));
        let requests = keyframe_requests.clone();
        let task = tokio::spawn(async move {
            let units = clip.access_units();
            let mut clock = interval(FRAME_INTERVAL);
            // On a slow machine, catching up in a burst would make the encoder drop frames.
            clock.set_missed_tick_behavior(MissedTickBehavior::Delay);
            let mut position = 0;
            loop {
                clock.tick().await;
                if source.take_keyframe_request() {
                    requests.fetch_add(1, Ordering::SeqCst);
                    position = 0;
                }
                source.capture_encoded_frame(&libwebrtc::video_frame::EncodedVideoFrame {
                    codec: EncodedVideoCodec::H264,
                    payload: units[position],
                    timestamp_us: 0,
                    frame_type: if position == 0 {
                        EncodedFrameType::Key
                    } else {
                        EncodedFrameType::Delta
                    },
                    resolution: VideoResolution { width: clip.width, height: clip.height },
                    frame_metadata: None,
                });
                position = (position + 1) % units.len();
            }
        });
        Self { keyframe_requests, task }
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Two connected peers; the first sends every clip and the second receives them.
struct Call {
    sender: PeerConnection,
    receiver: PeerConnection,
    players: Vec<Player>,
    streams: Vec<NativeVideoStream>,
    trickle: Vec<JoinHandle<()>>,
}

impl Call {
    async fn start(clips: &[Clip]) -> Self {
        let factory = PeerConnectionFactory::default();
        let sender = factory.create_peer_connection(RtcConfiguration::default()).unwrap();
        let receiver = factory.create_peer_connection(RtcConfiguration::default()).unwrap();

        let (track_tx, mut track_rx) = mpsc::unbounded_channel();
        receiver.on_track(Some(Box::new(move |event| {
            let _ = track_tx.send(event.track);
        })));

        let h264: Vec<_> = factory
            .get_rtp_sender_capabilities(MediaType::Video)
            .codecs
            .into_iter()
            .filter(|codec| codec.mime_type.eq_ignore_ascii_case("video/H264"))
            .collect();
        let mut sources = Vec::new();
        for clip in clips {
            let source = NativeVideoSource::new_encoded(VideoResolution {
                width: clip.width,
                height: clip.height,
            });
            let track = factory.create_video_track(clip.name, source.clone());
            let transceiver = sender
                .add_transceiver(
                    track.into(),
                    RtpTransceiverInit {
                        direction: RtpTransceiverDirection::SendOnly,
                        stream_ids: vec![clip.name.to_owned()],
                        send_encodings: vec![RtpEncodingParameters::default()],
                    },
                )
                .unwrap();
            transceiver.set_codec_preferences(h264.clone()).unwrap();
            transceiver.sender().set_video_encoder_backend(VideoEncoderBackend::PreEncoded);
            sources.push(source);
        }

        let candidates = |from: &PeerConnection| {
            let (tx, rx) = mpsc::unbounded_channel();
            from.on_ice_candidate(Some(Box::new(move |candidate| {
                let _ = tx.send(candidate);
            })));
            rx
        };
        let from_sender = candidates(&sender);
        let from_receiver = candidates(&receiver);

        let offer = sender.create_offer(OfferOptions::default()).await.unwrap();
        sender.set_local_description(offer.clone()).await.unwrap();
        receiver.set_remote_description(offer).await.unwrap();
        let answer = receiver.create_answer(AnswerOptions::default()).await.unwrap();
        receiver.set_local_description(answer.clone()).await.unwrap();
        sender.set_remote_description(answer).await.unwrap();
        let trickle =
            vec![trickle(from_sender, receiver.clone()), trickle(from_receiver, sender.clone())];

        let mut tracks = Vec::new();
        for _ in clips {
            let track = timeout(FRAME_TIMEOUT, track_rx.recv()).await.unwrap().unwrap();
            let MediaStreamTrack::Video(track) = track else { panic!("expected a video track") };
            tracks.push(track);
        }
        let streams = clips
            .iter()
            .map(|clip| {
                let track = tracks.iter().find(|track| track.id() == clip.name).unwrap();
                // Unbounded, so that the tests see every frame.
                let options = NativeVideoStreamOptions { queue_size_frames: Some(0) };
                NativeVideoStream::with_options(track.clone(), options)
            })
            .collect();
        let players = sources
            .into_iter()
            .zip(clips)
            .map(|(source, clip)| Player::start(source, *clip))
            .collect();

        Self { sender, receiver, players, streams, trickle }
    }

    async fn next_frame(&mut self, track: usize) -> BoxVideoFrame {
        timeout(FRAME_TIMEOUT, self.streams[track].next())
            .await
            .expect("no video frame arrived")
            .expect("the video stream ended")
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.trickle.iter().for_each(JoinHandle::abort);
        self.sender.close();
        self.receiver.close();
    }
}

fn trickle(
    mut candidates: mpsc::UnboundedReceiver<IceCandidate>,
    to: PeerConnection,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(candidate) = candidates.recv().await {
            let _ = to.add_ice_candidate(candidate).await;
        }
    })
}

/// What the test decoders attach to their frames.
struct Picture {
    decoder: usize,
    rtp_timestamp: u32,
}

/// Calls a closure with the decoder's id for every unit.
struct FnDecoder<F>(usize, F);

impl<F> ExternalVideoDecoder for FnDecoder<F>
where
    F: FnMut(usize, ExternalUnit<'_>) -> Result<Option<ExternalFrame>, ExternalDecodeError> + Send,
{
    fn decode(
        &mut self,
        unit: ExternalUnit<'_>,
    ) -> Result<Option<ExternalFrame>, ExternalDecodeError> {
        (self.1)(self.0, unit)
    }
}

/// Installs a factory that numbers its decoders from zero, and returns how many it made.
fn install<F, D>(new_decode: F) -> Arc<AtomicUsize>
where
    F: Fn() -> D + Send + Sync + 'static,
    D: FnMut(usize, ExternalUnit<'_>) -> Result<Option<ExternalFrame>, ExternalDecodeError>
        + Send
        + 'static,
{
    let created = Arc::new(AtomicUsize::new(0));
    let next_id = created.clone();
    set_h264_decoder_factory(Box::new(move || {
        let id = next_id.fetch_add(1, Ordering::SeqCst);
        Some(Box::new(FnDecoder(id, new_decode())))
    }));
    created
}

fn frame_with(unit: &ExternalUnit<'_>, payload: Arc<dyn Any + Send + Sync>) -> ExternalFrame {
    ExternalFrame {
        rtp_timestamp: unit.rtp_timestamp,
        width: unit.width,
        height: unit.height,
        payload,
    }
}

fn picture(decoder: usize, unit: &ExternalUnit<'_>) -> ExternalFrame {
    frame_with(unit, Arc::new(Picture { decoder, rtp_timestamp: unit.rtp_timestamp }))
}

fn payload_of(frame: &BoxVideoFrame) -> Option<Arc<dyn Any + Send + Sync>> {
    frame.buffer.as_native().and_then(|buffer| buffer.external_payload())
}

fn picture_of(frame: &BoxVideoFrame) -> Arc<Picture> {
    payload_of(frame).expect("no payload").downcast().expect("unexpected payload type")
}

fn assert_builtin(frame: &BoxVideoFrame) {
    // VideoToolbox hands out pixel buffers; every other builtin decoder writes I420.
    let expected =
        if cfg!(target_os = "macos") { VideoBufferType::Native } else { VideoBufferType::I420 };
    assert_eq!(frame.buffer.buffer_type(), expected);
    assert!(payload_of(frame).is_none());
}

#[tokio::test]
async fn each_track_gets_its_own_decoder() {
    let _turn = take_turn().await;
    let created = install(|| |id, unit: ExternalUnit<'_>| Ok(Some(picture(id, &unit))));
    let mut call = Call::start(&[SMALL, LARGE]).await;

    let mut decoders = Vec::new();
    for track in 0..2 {
        let first = picture_of(&call.next_frame(track).await).decoder;
        for _ in 0..20 {
            assert_eq!(picture_of(&call.next_frame(track).await).decoder, first);
        }
        decoders.push(first);
    }

    assert_ne!(decoders[0], decoders[1]);
    assert_eq!(created.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn frame_carries_payload_and_real_size() {
    let _turn = take_turn().await;
    install(|| |id, unit: ExternalUnit<'_>| Ok(Some(picture(id, &unit))));
    let mut call = Call::start(&[SMALL, LARGE]).await;

    for (track, clip) in [SMALL, LARGE].into_iter().enumerate() {
        // More than one GOP: delta frames carry the size too.
        for _ in 0..35 {
            let frame = call.next_frame(track).await;
            assert_eq!(frame.buffer.buffer_type(), VideoBufferType::Native);
            assert_eq!((frame.buffer.width(), frame.buffer.height()), (clip.width, clip.height));
            picture_of(&frame);
        }

        // The pixels stay with the application; a CPU conversion yields a black frame.
        let frame = call.next_frame(track).await;
        let black = VideoFrameBufferExt::to_i420(frame.buffer.as_native().unwrap());
        assert_eq!((black.width(), black.height()), (clip.width, clip.height));
        let (y, u, v) = black.data();
        assert!(y.iter().all(|&luma| luma == 0));
        assert!(u.iter().chain(v).all(|&chroma| chroma == 128));
    }
}

#[tokio::test]
async fn needs_keyframe_reaches_the_sender() {
    let _turn = take_turn().await;
    let fail_next = Arc::new(AtomicBool::new(false));
    let (after_failure_tx, mut after_failure) = mpsc::unbounded_channel();
    let failing = fail_next.clone();
    install(move || {
        let (failing, after_failure) = (failing.clone(), after_failure_tx.clone());
        let mut failed = false;
        move |id, unit: ExternalUnit<'_>| {
            if std::mem::take(&mut failed) {
                let _ = after_failure.send(unit.keyframe);
            }
            if !unit.keyframe && failing.swap(false, Ordering::SeqCst) {
                failed = true;
                return Err(ExternalDecodeError::NeedsKeyframe);
            }
            Ok(Some(picture(id, &unit)))
        }
    });
    let mut call = Call::start(&[SMALL]).await;
    for _ in 0..10 {
        call.next_frame(0).await;
    }
    let requests = call.players[0].keyframe_requests.clone();
    let before = requests.load(Ordering::SeqCst);

    fail_next.store(true, Ordering::SeqCst);

    timeout(Duration::from_secs(2), async {
        while requests.load(Ordering::SeqCst) == before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the sender saw no keyframe request");
    // The same decoder goes on, and with a keyframe.
    assert_eq!(timeout(FRAME_TIMEOUT, after_failure.recv()).await.unwrap(), Some(true));
    for _ in 0..30 {
        assert_eq!(picture_of(&call.next_frame(0).await).decoder, 0);
    }
}

#[tokio::test]
async fn fallback_switches_to_the_builtin_decoder() {
    let _turn = take_turn().await;
    let created = install(|| |_, _: ExternalUnit<'_>| Err(ExternalDecodeError::Fallback));
    let mut call = Call::start(&[SMALL]).await;

    for _ in 0..10 {
        let frame = call.next_frame(0).await;
        assert_builtin(&frame);
        assert_eq!((frame.buffer.width(), frame.buffer.height()), (SMALL.width, SMALL.height));
    }
    assert_eq!(created.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn decoder_failing_on_every_keyframe_falls_back() {
    let _turn = take_turn().await;
    install(|| |_, _: ExternalUnit<'_>| Err(ExternalDecodeError::NeedsKeyframe));
    let mut call = Call::start(&[SMALL]).await;

    assert_builtin(&call.next_frame(0).await);
}

/// A factory cannot be removed again, so this runs in a process of its own.
#[tokio::test]
async fn no_factory_keeps_builtin_behaviour() {
    if std::env::var_os(NO_FACTORY_CHILD).is_none() {
        let _turn = take_turn().await;
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["no_factory_keeps_builtin_behaviour", "--exact"])
            .env(NO_FACTORY_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let mut call = Call::start(&[SMALL]).await;
    for _ in 0..10 {
        assert_builtin(&call.next_frame(0).await);
    }
}

#[tokio::test]
async fn declining_factory_keeps_the_builtin_decoder() {
    let _turn = take_turn().await;
    set_h264_decoder_factory(Box::new(|| None));
    let mut call = Call::start(&[SMALL]).await;

    for _ in 0..10 {
        assert_builtin(&call.next_frame(0).await);
    }
}

#[tokio::test]
async fn panicking_decoder_falls_back() {
    let _turn = take_turn().await;
    install(|| {
        let mut decoded = 0;
        move |id, unit: ExternalUnit<'_>| {
            decoded += 1;
            // On the second keyframe, which the builtin decoder can continue from.
            assert!(!(unit.keyframe && decoded > 1), "intentional test panic");
            Ok(Some(picture(id, &unit)))
        }
    });
    let mut call = Call::start(&[SMALL]).await;

    let mut external = 0;
    let frame = loop {
        let frame = call.next_frame(0).await;
        if payload_of(&frame).is_none() {
            break frame;
        }
        external += 1;
    };
    assert!(external > 0);
    assert_builtin(&frame);
    assert_builtin(&call.next_frame(0).await);
}

#[tokio::test]
async fn pending_frame_arrives_with_a_later_unit() {
    let _turn = take_turn().await;
    // Every other unit stays pending, and only those units ever yield a frame.
    install(|| {
        let mut pending = None;
        move |id, unit: ExternalUnit<'_>| match pending.take() {
            None => {
                pending = Some(picture(id, &unit));
                Ok(None)
            }
            frame => Ok(frame),
        }
    });
    let mut call = Call::start(&[SMALL]).await;

    // WebRTC forgets its units after an error and drops a frame whose unit it does not know, so
    // a frame arrives only if its unit stayed pending without one.
    let mut previous = picture_of(&call.next_frame(0).await).rtp_timestamp;
    for _ in 0..20 {
        let rtp_timestamp = picture_of(&call.next_frame(0).await).rtp_timestamp;
        let step = rtp_timestamp.wrapping_sub(previous);
        assert!((1..i32::MAX as u32).contains(&step), "a frame arrived twice or out of order");
        previous = rtp_timestamp;
    }
}

#[tokio::test]
async fn payloads_and_decoders_are_dropped_once() {
    struct Counted(Arc<AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    let _turn = take_turn().await;
    let created = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicUsize::new(0));
    let decoders_dropped = Arc::new(AtomicUsize::new(0));
    let (counted, drops, decoder_drops) =
        (created.clone(), dropped.clone(), decoders_dropped.clone());
    install(move || {
        let (counted, drops) = (counted.clone(), drops.clone());
        let decoder = Counted(decoder_drops.clone());
        move |_, unit: ExternalUnit<'_>| {
            let _owned_by_the_decoder = &decoder;
            counted.fetch_add(1, Ordering::SeqCst);
            Ok(Some(frame_with(&unit, Arc::new(Counted(drops.clone())))))
        }
    });
    let live = || created.load(Ordering::SeqCst) - dropped.load(Ordering::SeqCst);

    for calls in 1..=3 {
        let mut call = Call::start(&[SMALL]).await;
        for _ in 0..10 {
            call.next_frame(0).await;
        }
        let frame = call.next_frame(0).await;
        drop(call);

        // The frame outlives its call, and its payload outlives the frame.
        timeout(FRAME_TIMEOUT, async {
            while live() != 1 || decoders_dropped.load(Ordering::SeqCst) != calls {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("payloads or decoders leaked");
        let payload = payload_of(&frame).unwrap();
        drop(frame);
        assert_eq!(live(), 1);
        std::thread::spawn(move || drop(payload)).join().unwrap();
        assert_eq!(live(), 0);
    }
}
