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

//! Lets the application decode received H.264 itself, for example on the GPU.
//!
//! Every received H.264 stream gets its own [`ExternalVideoDecoder`] from the factory given to
//! [`set_h264_decoder_factory`]. A frame it returns reaches the
//! [`NativeVideoStream`](crate::video_stream::native::NativeVideoStream) without a copy: its
//! buffer is a [`NativeBuffer`](crate::video_frame::native::NativeBuffer) whose
//! [`external_payload`](crate::video_frame::native::NativeBuffer::external_payload) is what the
//! decoder attached. WebRTC never looks at the picture, so converting such a buffer to I420
//! yields a black frame.
//!
//! ```
//! use std::sync::Arc;
//!
//! use libwebrtc::external_decoder::{
//!     set_h264_decoder_factory, ExternalDecodeError, ExternalFrame, ExternalUnit,
//!     ExternalVideoDecoder,
//! };
//!
//! struct Texture(u32);
//!
//! struct Decoder;
//!
//! impl ExternalVideoDecoder for Decoder {
//!     fn decode(
//!         &mut self,
//!         unit: ExternalUnit<'_>,
//!     ) -> Result<Option<ExternalFrame>, ExternalDecodeError> {
//!         let texture = Texture(unit.rtp_timestamp);
//!         Ok(Some(ExternalFrame {
//!             rtp_timestamp: unit.rtp_timestamp,
//!             width: unit.width,
//!             height: unit.height,
//!             payload: Arc::new(texture),
//!         }))
//!     }
//! }
//!
//! set_h264_decoder_factory(Box::new(|| Some(Box::new(Decoder))));
//! ```

pub use webrtc_sys::external_video_decoder::{
    set_h264_decoder_factory, ExternalDecodeError, ExternalDecoderFactory, ExternalFrame,
    ExternalUnit, ExternalVideoDecoder,
};
