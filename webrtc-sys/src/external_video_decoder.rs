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

//! H.264 decoding by the application.
//!
//! WebRTC creates one decoder per received stream. With a factory installed through
//! [`set_h264_decoder_factory`], every H.264 stream first asks the application for an
//! [`ExternalVideoDecoder`]. The frames it returns are opaque to WebRTC: they travel as native
//! buffers with the application's payload attached.

use std::{
    any::Any,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{Arc, Mutex, PoisonError},
};

use crate::video_frame_buffer::ffi::VideoFrameBuffer;

#[cxx::bridge(namespace = "livekit_ffi")]
pub(crate) mod ffi {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    #[repr(i32)]
    enum ExternalDecodeStatus {
        Frame,
        Pending,
        NeedsKeyframe,
        Fallback,
    }

    struct ExternalDecodeInput<'a> {
        payload: &'a [u8],
        keyframe: bool,
        rtp_timestamp: u32,
        width: u32,
        height: u32,
    }

    /// Everything but `status` is meaningful only for `ExternalDecodeStatus::Frame`.
    struct ExternalDecodeOutput {
        status: ExternalDecodeStatus,
        rtp_timestamp: u32,
        width: i32,
        height: i32,
        payload: Box<ExternalPayload>,
    }

    extern "C++" {
        include!("livekit/video_frame_buffer.h");

        type VideoFrameBuffer = crate::video_frame_buffer::ffi::VideoFrameBuffer;
    }

    unsafe extern "C++" {
        include!("livekit/external_video_decoder.h");

        /// Returns the payload that `buffer` owns, or null if it is not an external frame.
        fn external_frame_payload(buffer: &VideoFrameBuffer) -> *const ExternalPayload;
    }

    extern "Rust" {
        type ExternalPayload;
        type ExternalDecoder;

        fn has_external_h264_decoder_factory() -> bool;
        fn new_external_h264_decoder() -> Box<ExternalDecoder>;
        fn is_active(self: &ExternalDecoder) -> bool;
        fn decode(self: &mut ExternalDecoder, input: ExternalDecodeInput) -> ExternalDecodeOutput;
        fn release(self: &mut ExternalDecoder);
    }
}

/// One encoded access unit, as received.
#[derive(Debug, Clone, Copy)]
pub struct ExternalUnit<'a> {
    /// The bitstream in Annex B format.
    pub payload: &'a [u8],
    /// Whether decoding can start with this unit.
    pub keyframe: bool,
    /// Identifies the unit within its stream (90 kHz).
    pub rtp_timestamp: u32,
    /// Width in pixels of the latest keyframe, or 0 if it is not known.
    pub width: u32,
    /// Height in pixels of the latest keyframe, or 0 if it is not known.
    pub height: u32,
}

/// One decoded frame.
#[derive(Clone)]
pub struct ExternalFrame {
    /// The [`ExternalUnit::rtp_timestamp`] of the unit that this frame was decoded from.
    ///
    /// WebRTC drops frames with any other timestamp.
    pub rtp_timestamp: u32,
    /// Width in pixels. Must not be 0.
    pub width: u32,
    /// Height in pixels. Must not be 0.
    pub height: u32,
    /// The picture itself.
    ///
    /// WebRTC drops its reference together with the last copy of the frame, on any thread.
    pub payload: Arc<dyn Any + Send + Sync>,
}

/// Why a unit could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalDecodeError {
    /// Decoding can go on with a keyframe, which WebRTC then requests from the sender.
    ///
    /// WebRTC gives up on a decoder that keeps failing on keyframes and treats it like
    /// [`ExternalDecodeError::Fallback`].
    NeedsKeyframe,
    /// This decoder cannot decode the stream.
    ///
    /// The decoder is dropped and the builtin one takes over with the same unit. If the platform
    /// has no builtin H.264 decoder, the stream stays without frames.
    Fallback,
}

/// Decodes one received H.264 stream.
///
/// Calls never overlap, but they can come from different threads.
pub trait ExternalVideoDecoder: Send {
    /// Decodes `unit`.
    ///
    /// `Ok(None)` means that the frame is still pending; a later call can return it. WebRTC
    /// remembers only the latest few units, so a decoder should not hold back more than a handful.
    ///
    /// A panic counts as [`ExternalDecodeError::Fallback`].
    fn decode(
        &mut self,
        unit: ExternalUnit<'_>,
    ) -> Result<Option<ExternalFrame>, ExternalDecodeError>;
}

/// Creates the decoder of one stream, or returns `None` to leave it to the builtin decoder.
pub type ExternalDecoderFactory =
    Box<dyn Fn() -> Option<Box<dyn ExternalVideoDecoder>> + Send + Sync>;

static H264_FACTORY: Mutex<Option<Arc<ExternalDecoderFactory>>> = Mutex::new(None);

/// Installs the process-wide source of H.264 decoders.
///
/// The factory is asked whenever WebRTC sets up an H.264 decoder: once per received stream, and
/// again if WebRTC has to set it up anew. A later call replaces the factory for decoders created
/// afterwards.
///
/// While a factory is installed, H.264 is offered for receiving even if the platform has no
/// builtin decoder for it. Install it before creating peer connections, because they read the
/// supported codecs early.
pub fn set_h264_decoder_factory(factory: ExternalDecoderFactory) {
    let previous =
        H264_FACTORY.lock().unwrap_or_else(PoisonError::into_inner).replace(Arc::new(factory));
    // Outside the lock, because dropping it runs application code.
    drop(previous);
}

/// Returns the payload attached to `buffer` if it holds an [`ExternalFrame`].
pub fn external_payload(buffer: &VideoFrameBuffer) -> Option<Arc<dyn Any + Send + Sync>> {
    // SAFETY: the pointer is null or points into the C++ buffer, which `buffer` keeps alive and
    // which never changes its payload.
    unsafe { ffi::external_frame_payload(buffer).as_ref() }?.0.clone()
}

fn h264_factory() -> Option<Arc<ExternalDecoderFactory>> {
    H264_FACTORY.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn has_external_h264_decoder_factory() -> bool {
    // Without a clone, whose drop could be the last one and run application code.
    H264_FACTORY.lock().unwrap_or_else(PoisonError::into_inner).is_some()
}

fn new_external_h264_decoder() -> Box<ExternalDecoder> {
    Box::new(ExternalDecoder(h264_factory().and_then(ask)))
}

fn ask(factory: Arc<ExternalDecoderFactory>) -> Option<Box<dyn ExternalVideoDecoder>> {
    guard("H.264 decoder factory", || {
        let decoder = factory();
        // The last reference if the factory was replaced meanwhile.
        drop(factory);
        decoder
    })
    .flatten()
}

/// Runs application code. A panic must not unwind into WebRTC and is reported as `None`.
///
/// Dropping a value of the application is application code too, so it has to happen in `call`.
fn guard<T>(what: &str, call: impl FnOnce() -> T) -> Option<T> {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(value) => Some(value),
        Err(panic) => {
            log::error!("external {what} panicked");
            // Dropping the panic value could panic again.
            std::mem::forget(panic);
            None
        }
    }
}

/// What an [`ExternalFrame`] carries through WebRTC; empty if there is no frame.
pub(crate) struct ExternalPayload(Option<Arc<dyn Any + Send + Sync>>);

impl Drop for ExternalPayload {
    fn drop(&mut self) {
        guard("frame payload", || drop(self.0.take()));
    }
}

/// The application's decoder; empty if it declined the stream or gave up on it.
pub(crate) struct ExternalDecoder(Option<Box<dyn ExternalVideoDecoder>>);

impl ExternalDecoder {
    fn is_active(&self) -> bool {
        self.0.is_some()
    }

    fn decode(&mut self, input: ffi::ExternalDecodeInput<'_>) -> ffi::ExternalDecodeOutput {
        let unit = ExternalUnit {
            payload: input.payload,
            keyframe: input.keyframe,
            rtp_timestamp: input.rtp_timestamp,
            width: input.width,
            height: input.height,
        };
        let result = match &mut self.0 {
            Some(decoder) => guard("H.264 decoder", || decoder.decode(unit))
                .unwrap_or(Err(ExternalDecodeError::Fallback)),
            None => Err(ExternalDecodeError::Fallback),
        };
        let output = ffi::ExternalDecodeOutput::from(result);
        if output.status == ffi::ExternalDecodeStatus::Fallback {
            self.release();
        }
        output
    }

    fn release(&mut self) {
        guard("H.264 decoder", || drop(self.0.take()));
    }
}

impl Drop for ExternalDecoder {
    fn drop(&mut self) {
        self.release();
    }
}

impl From<Result<Option<ExternalFrame>, ExternalDecodeError>> for ffi::ExternalDecodeOutput {
    fn from(result: Result<Option<ExternalFrame>, ExternalDecodeError>) -> Self {
        let status = match result {
            Ok(Some(frame)) => {
                // Wrapped first, so that a rejected frame drops its payload safely too.
                let payload = Box::new(ExternalPayload(Some(frame.payload)));
                if let (Some(width), Some(height)) = (positive(frame.width), positive(frame.height))
                {
                    return Self {
                        status: ffi::ExternalDecodeStatus::Frame,
                        rtp_timestamp: frame.rtp_timestamp,
                        width,
                        height,
                        payload,
                    };
                }
                log::error!(
                    "external H.264 decoder returned a frame of {}x{} pixels",
                    frame.width,
                    frame.height
                );
                ffi::ExternalDecodeStatus::Fallback
            }
            Ok(None) => ffi::ExternalDecodeStatus::Pending,
            Err(ExternalDecodeError::NeedsKeyframe) => ffi::ExternalDecodeStatus::NeedsKeyframe,
            Err(ExternalDecodeError::Fallback) => ffi::ExternalDecodeStatus::Fallback,
        };
        let payload = Box::new(ExternalPayload(None));
        Self { status, rtp_timestamp: 0, width: 0, height: 0, payload }
    }
}

fn positive(size: u32) -> Option<i32> {
    i32::try_from(size).ok().filter(|&size| size > 0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[cxx::bridge(namespace = "livekit_ffi")]
    pub mod ffi_tests {
        unsafe extern "C++" {
            include!("livekit/video_decoder_factory.h");

            fn h264_formats_without_builtin_for_test() -> usize;
            fn decode_h264_without_builtin_for_test() -> Vec<i32>;
        }
    }

    // From modules/video_coding/include/video_error_codes.h.
    const WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE: i32 = -13;

    struct GivesUp(Arc<AtomicUsize>);

    impl ExternalVideoDecoder for GivesUp {
        fn decode(
            &mut self,
            _unit: ExternalUnit<'_>,
        ) -> Result<Option<ExternalFrame>, ExternalDecodeError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(ExternalDecodeError::Fallback)
        }
    }

    /// One test, because its steps share the process-wide factory.
    #[test]
    fn external_decoder_without_a_builtin_one() {
        assert_eq!(ffi_tests::h264_formats_without_builtin_for_test(), 0);
        assert!(ffi_tests::decode_h264_without_builtin_for_test().is_empty());

        set_h264_decoder_factory(Box::new(|| None));
        assert!(ffi_tests::h264_formats_without_builtin_for_test() > 0);
        assert!(ffi_tests::decode_h264_without_builtin_for_test().is_empty());

        let (created, decoded) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let (creations, decodes) = (created.clone(), decoded.clone());
        set_h264_decoder_factory(Box::new(move || {
            creations.fetch_add(1, Ordering::SeqCst);
            Some(Box::new(GivesUp(decodes.clone())))
        }));
        // Every unit fails without a crash.
        assert_eq!(
            ffi_tests::decode_h264_without_builtin_for_test(),
            [WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE; 3]
        );
        // The decoder is gone after giving up, until WebRTC configures it anew.
        assert_eq!(decoded.load(Ordering::SeqCst), 2);
        assert_eq!(created.load(Ordering::SeqCst), 2);
    }

    struct PanicsOnDrop;

    impl Drop for PanicsOnDrop {
        fn drop(&mut self) {
            panic!("intentional test panic");
        }
    }

    /// Returns `frame` once and owns a value that panics when the decoder is dropped.
    struct Decoder {
        frame: Option<ExternalFrame>,
        _on_drop: Option<PanicsOnDrop>,
    }

    impl ExternalVideoDecoder for Decoder {
        fn decode(
            &mut self,
            _unit: ExternalUnit<'_>,
        ) -> Result<Option<ExternalFrame>, ExternalDecodeError> {
            Ok(self.frame.take())
        }
    }

    fn panics(call: impl FnOnce()) -> bool {
        catch_unwind(AssertUnwindSafe(call)).is_err()
    }

    #[test]
    fn payload_that_panics_on_drop_is_contained() {
        let payload = ExternalPayload(Some(Arc::new(PanicsOnDrop)));
        assert!(!panics(|| drop(payload)));
    }

    #[test]
    fn decoder_that_panics_on_drop_is_contained() {
        let decoder = || {
            let decoder = Decoder { frame: None, _on_drop: Some(PanicsOnDrop) };
            ExternalDecoder(Some(Box::new(decoder)))
        };
        let dropped = decoder();
        assert!(!panics(|| drop(dropped)));

        let mut released = decoder();
        assert!(!panics(|| released.release()));
        assert!(!released.is_active());
    }

    #[test]
    fn rejected_frame_that_panics_on_drop_is_contained() {
        let frame = ExternalFrame {
            rtp_timestamp: 0,
            width: 0,
            height: 2,
            payload: Arc::new(PanicsOnDrop),
        };
        let mut decoder =
            ExternalDecoder(Some(Box::new(Decoder { frame: Some(frame), _on_drop: None })));
        let input = ffi::ExternalDecodeInput {
            payload: &[],
            keyframe: true,
            rtp_timestamp: 0,
            width: 2,
            height: 2,
        };
        let mut status = None;
        assert!(!panics(|| status = Some(decoder.decode(input).status)));
        assert_eq!(status, Some(ffi::ExternalDecodeStatus::Fallback));
    }

    /// The factory can be replaced while it runs; the call then holds its last reference.
    #[test]
    fn replaced_factory_that_panics_on_drop_is_contained() {
        let on_drop = PanicsOnDrop;
        let factory: ExternalDecoderFactory = Box::new(move || {
            let _owned_by_the_factory = &on_drop;
            None
        });
        let mut active = None;
        assert!(!panics(|| active = Some(ask(Arc::new(factory)).is_some())));
        assert_eq!(active, Some(false));
    }
}
