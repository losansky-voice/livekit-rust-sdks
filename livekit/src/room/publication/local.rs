// Copyright 2025 LiveKit, Inc.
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

use std::{
    fmt::Debug,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use livekit_protocol::{self as proto, AudioTrackFeature, PacketTrailerFeature};
use parking_lot::Mutex;

use super::TrackPublicationInner;
use libwebrtc::{RtcError, RtcErrorType};

use crate::{
    e2ee::EncryptionType,
    options::{FecProtection, TrackPublishOptions},
    prelude::*,
};

#[derive(Default)]
struct LocalInfo {
    publish_options: Mutex<TrackPublishOptions>,
    unpublished_for_republish: AtomicBool,
    unpublished_by_server: AtomicBool,
    /// Serializes the mute states sent for this publication.
    mute_lock: tokio::sync::Mutex<()>,
    /// Whether a mute update is waiting that has not read the state yet.
    mute_update_waits: AtomicBool,
}

#[derive(Clone)]
pub struct LocalTrackPublication {
    inner: Arc<TrackPublicationInner>,
    local: Arc<LocalInfo>,
}

impl Debug for LocalTrackPublication {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalTrackPublication")
            .field("sid", &self.sid())
            .field("name", &self.name())
            .field("kind", &self.kind())
            .finish()
    }
}

impl LocalTrackPublication {
    pub(crate) fn new(info: proto::TrackInfo, track: LocalTrack) -> Self {
        Self {
            inner: super::new_inner(info, Some(track.into())),
            local: Arc::new(LocalInfo::default()),
        }
    }

    pub(crate) fn on_muted(&self, f: impl Fn(TrackPublication) + Send + 'static) {
        *self.inner.events.muted.lock() = Some(Box::new(f));
    }

    pub(crate) fn on_unmuted(&self, f: impl Fn(TrackPublication) + Send + 'static) {
        *self.inner.events.unmuted.lock() = Some(Box::new(f));
    }

    pub(crate) fn set_track(&self, track: Option<Track>) {
        super::set_track(&self.inner, &TrackPublication::Local(self.clone()), track);
    }

    pub(crate) fn mark_unpublished_for_republish(&self) {
        self.local.unpublished_for_republish.store(true, Ordering::Relaxed);
    }

    /// Returns whether this publication's unpublish event came from automatic republish.
    #[doc(hidden)]
    pub fn was_unpublished_for_republish(&self) -> bool {
        self.local.unpublished_for_republish.load(Ordering::Relaxed)
    }

    pub(crate) fn mark_unpublished_by_server(&self) {
        self.local.unpublished_by_server.store(true, Ordering::Relaxed);
    }

    /// Returns whether the server took this publication away.
    #[doc(hidden)]
    pub fn was_unpublished_by_server(&self) -> bool {
        self.local.unpublished_by_server.load(Ordering::Relaxed)
    }

    /// Notes that the server has to learn the mute state. Returns `false` if an update is already
    /// waiting, which will read the newest state itself.
    pub(crate) fn request_mute_update(&self) -> bool {
        !self.local.mute_update_waits.swap(true, Ordering::AcqRel)
    }

    /// Sends the current mute state once earlier sends for this publication have completed.
    ///
    /// The server keeps the last state it receives, so reading it only now keeps updates from
    /// overtaking each other. Nothing is sent once the track is no longer published: the server
    /// does not know it anymore, and its replacement is announced with its own state.
    pub(crate) async fn send_mute_state<F, Fut>(&self, send: F)
    where
        F: FnOnce(proto::MuteTrackRequest) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _guard = self.local.mute_lock.lock().await;
        // Before reading, so that a change that comes later asks for another update.
        self.local.mute_update_waits.swap(false, Ordering::AcqRel);
        let Some(track) = self.track() else { return };
        send(proto::MuteTrackRequest { sid: self.sid().into(), muted: track.is_muted() }).await;
    }

    pub(crate) fn proto_info(&self) -> proto::TrackInfo {
        self.inner.info.read().proto_info.clone()
    }

    #[allow(dead_code)]
    pub(crate) fn update_info(&self, info: proto::TrackInfo) {
        super::update_info(&self.inner, &TrackPublication::Local(self.clone()), info);
    }

    pub(crate) fn update_publish_options(&self, opts: TrackPublishOptions) {
        *self.local.publish_options.lock() = opts;
    }

    pub fn publish_options(&self) -> TrackPublishOptions {
        self.local.publish_options.lock().clone()
    }

    /// Changes the FlexFEC protection this published video track sends, without renegotiation.
    ///
    /// The protection is kept in [`Self::publish_options`], so a full reconnect republishes the
    /// track with it. It has no effect on audio or simulcast tracks, which do not negotiate
    /// `flexfec-03`, or when [`RoomOptions::flex_fec`](crate::RoomOptions::flex_fec) is disabled.
    ///
    /// Fails with [`RtcErrorType::InvalidState`] once the publication no longer has a track: after
    /// it was unpublished, or replaced by a full reconnect. In that case use the publication from
    /// [`RoomEvent::LocalTrackRepublished`](crate::RoomEvent::LocalTrackRepublished). When the
    /// sender rejects the change, for example because it was already stopped, the publish options
    /// keep their previous protection.
    pub fn set_fec_protection(&self, protection: FecProtection) -> Result<(), RtcError> {
        let Some(track) = self.track() else {
            return Err(RtcError {
                error_type: RtcErrorType::InvalidState,
                message: format!(
                    "track {} is no longer published; after a full reconnect, use the publication \
                     from RoomEvent::LocalTrackRepublished",
                    self.sid()
                ),
            });
        };
        // Holding the options lock serializes concurrent calls, and the cached protection changes
        // only once the sender accepted it, so a republish never reads a rejected value.
        let mut options = self.local.publish_options.lock();
        if let LocalTrack::Video(track) = &track {
            track.set_fec_protection(protection.into())?;
        }
        options.fec = protection;
        Ok(())
    }

    pub fn mute(&self) {
        if let Some(track) = self.track() {
            track.mute();
        }

        if let Some(mute_update_needed) = self.inner.events.muted.lock().as_ref() {
            mute_update_needed(TrackPublication::Local(self.clone()))
        }
    }

    pub fn unmute(&self) {
        if let Some(track) = self.track() {
            track.unmute();
        }

        if let Some(unmute_update_needed) = self.inner.events.unmuted.lock().as_ref() {
            unmute_update_needed(TrackPublication::Local(self.clone()))
        }
    }

    pub fn sid(&self) -> TrackSid {
        self.inner.info.read().sid.clone()
    }

    pub fn name(&self) -> String {
        self.inner.info.read().name.clone()
    }

    pub fn kind(&self) -> TrackKind {
        self.inner.info.read().kind
    }

    pub fn source(&self) -> TrackSource {
        self.inner.info.read().source
    }

    pub fn simulcasted(&self) -> bool {
        self.inner.info.read().simulcasted
    }

    pub fn dimension(&self) -> TrackDimension {
        self.inner.info.read().dimension
    }

    pub fn track(&self) -> Option<LocalTrack> {
        self.inner.info.read().track.clone().map(|track| track.try_into().unwrap())
    }

    pub fn mime_type(&self) -> String {
        self.inner.info.read().mime_type.clone()
    }

    pub fn is_muted(&self) -> bool {
        if let Some(track) = self.track() {
            return track.is_muted();
        }

        self.inner.info.read().muted
    }

    pub fn is_remote(&self) -> bool {
        false
    }

    pub fn encryption_type(&self) -> EncryptionType {
        self.inner.info.read().encryption_type
    }

    pub fn audio_features(&self) -> Vec<AudioTrackFeature> {
        self.inner.info.read().audio_features.clone()
    }

    pub fn frame_metadata_features(&self) -> Vec<PacketTrailerFeature> {
        self.inner.info.read().frame_metadata_features.clone()
    }
}

#[cfg(test)]
mod tests {
    use libwebrtc::{
        prelude::{RtcVideoSource, VideoResolution},
        video_source::native::NativeVideoSource,
        RtcErrorType,
    };
    use livekit_protocol as proto;

    use super::LocalTrackPublication;
    use crate::{
        options::{FecProtection, FecProtectionLevel},
        prelude::*,
    };

    /// Must run inside a Tokio runtime: the native video source spawns a keepalive task.
    fn video_publication() -> LocalTrackPublication {
        let source = NativeVideoSource::new(VideoResolution { width: 64, height: 64 }, false);
        let track = LocalVideoTrack::create_video_track("video", RtcVideoSource::Native(source));
        let info = proto::TrackInfo {
            sid: "TR_video".into(),
            r#type: proto::TrackType::Video as i32,
            ..Default::default()
        };
        LocalTrackPublication::new(info, LocalTrack::Video(track))
    }

    #[tokio::test]
    async fn fec_protection_is_kept_in_the_publish_options() {
        let publication = video_publication();
        let protection = FecProtection::fixed(FecProtectionLevel::High);
        publication.set_fec_protection(protection).unwrap();
        assert_eq!(publication.publish_options().fec, protection);
    }

    /// Once unpublished or replaced by a full reconnect, no sender reads these options anymore.
    #[tokio::test]
    async fn fec_protection_fails_without_a_track() {
        let publication = video_publication();
        publication.set_track(None);
        let before = publication.publish_options().fec;

        let error = publication
            .set_fec_protection(FecProtection::fixed(FecProtectionLevel::High))
            .unwrap_err();
        assert!(matches!(error.error_type, RtcErrorType::InvalidState));
        assert_eq!(publication.publish_options().fec, before);
    }

    /// During a full reconnect the old sender is stopped while the publication still has its
    /// track. A rejected change must not reach the options the republish reads.
    #[tokio::test]
    async fn rejected_fec_protection_keeps_the_publish_options() {
        use libwebrtc::prelude::{
            MediaType, PeerConnectionFactory, RtcConfiguration, RtpTransceiverDirection,
            RtpTransceiverInit,
        };

        let publication = video_publication();
        let factory = PeerConnectionFactory::default();
        let pc = factory.create_peer_connection(RtcConfiguration::default()).unwrap();
        let transceiver = pc
            .add_transceiver_for_media(
                MediaType::Video,
                RtpTransceiverInit {
                    direction: RtpTransceiverDirection::SendOnly,
                    stream_ids: vec![],
                    send_encodings: vec![],
                },
            )
            .unwrap();
        let Some(LocalTrack::Video(track)) = publication.track() else {
            panic!("expected a video track");
        };
        track.set_transceiver(Some(transceiver.clone()));
        transceiver.stop().unwrap();
        let before = publication.publish_options().fec;

        let result = publication.set_fec_protection(FecProtection::fixed(FecProtectionLevel::High));
        assert!(result.is_err(), "a stopped sender accepts no parameters");
        assert_eq!(publication.publish_options().fec, before);

        track.set_transceiver(None);
        pc.close();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod mute_tests {
    use std::time::Duration;

    use libwebrtc::{
        audio_source::native::NativeAudioSource,
        prelude::{AudioSourceOptions, RtcAudioSource},
    };

    use super::*;

    fn publication() -> (LocalTrackPublication, LocalAudioTrack) {
        let source = NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100);
        let track = LocalAudioTrack::create_audio_track("audio", RtcAudioSource::Native(source));
        let info = proto::TrackInfo { sid: "TR_audio".into(), ..Default::default() };
        let publication = LocalTrackPublication::new(info, LocalTrack::Audio(track.clone()));
        (publication, track)
    }

    /// What reaches the server if every send takes shorter than the one before.
    async fn states_sent(changes: &[bool]) -> Vec<bool> {
        let (publication, track) = publication();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for (index, muted) in changes.iter().enumerate() {
            match muted {
                true => track.mute(),
                false => track.unmute(),
            }
            if publication.request_mute_update() {
                let (publication, sent) = (publication.clone(), sent.clone());
                let takes = Duration::from_millis(10 * (changes.len() - index) as u64);
                tasks.push(tokio::spawn(async move {
                    let send = |request: proto::MuteTrackRequest| async move {
                        tokio::time::sleep(takes).await;
                        assert_eq!(request.sid, "TR_audio");
                        sent.lock().push(request.muted);
                    };
                    publication.send_mute_state(send).await;
                }));
            }
            // Some changes meet a send, others a waiting update.
            if index % 3 == 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        let sent = sent.lock().clone();
        sent
    }

    #[tokio::test]
    async fn the_last_mute_state_is_sent_last() {
        for muted in [true, false] {
            let changes: Vec<_> = (0..9).map(|index| (index % 2 == 0) == muted).collect();
            let sent = states_sent(&changes).await;
            assert_eq!(sent.last(), Some(&muted), "{sent:?}");
        }
    }

    /// While the connection is away, nothing is sent. The changes of that time must not all follow
    /// at once: the server drops requests when too many arrive together.
    #[tokio::test]
    async fn changes_that_wait_are_sent_as_one() {
        let changes: Vec<_> = (0..200).map(|index| index % 2 == 0).collect();
        let (publication, track) = publication();
        let away = publication.local.mute_lock.lock().await;
        let mut updates = 0;
        for muted in changes {
            match muted {
                true => track.mute(),
                false => track.unmute(),
            }
            updates += usize::from(publication.request_mute_update());
        }
        drop(away);
        assert_eq!(updates, 1);
    }

    #[tokio::test]
    async fn nothing_is_sent_for_a_track_that_is_gone() {
        let (publication, track) = publication();
        track.mute();
        publication.set_track(None);
        publication.send_mute_state(|_| async { panic!("sent") }).await;
    }
}
