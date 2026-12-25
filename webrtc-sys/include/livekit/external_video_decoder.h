/*
 * Copyright 2026 LiveKit, Inc.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

#pragma once

#include <cstdint>
#include <memory>

#include "api/video/video_frame_buffer.h"
#include "api/video_codecs/video_decoder.h"
#include "livekit/video_frame_buffer.h"
#include "rust/cxx.h"

namespace livekit_ffi {

// Defined in Rust, see external_video_decoder.rs.
struct ExternalPayload;

// A frame decoded by the application. WebRTC cannot read its pixels; it only
// keeps the application's payload alive as long as the frame.
class ExternalVideoFrameBuffer : public webrtc::VideoFrameBuffer {
 public:
  ExternalVideoFrameBuffer(int width,
                           int height,
                           rust::Box<ExternalPayload> payload);
  ~ExternalVideoFrameBuffer() override;

  Type type() const override;
  int width() const override;
  int height() const override;
  webrtc::scoped_refptr<webrtc::I420BufferInterface> ToI420() override;

  const ExternalPayload& payload() const { return *payload_; }

  static const ExternalVideoFrameBuffer* FromNative(
      const webrtc::VideoFrameBuffer* buffer);

 private:
  const int width_;
  const int height_;
  const rust::Box<ExternalPayload> payload_;
};

// Asks the application for an H.264 decoder. Returns null if it has none.
std::unique_ptr<webrtc::VideoDecoder> CreateExternalH264Decoder();

// Returns the payload that `buffer` owns, or null if it is no external frame.
const ExternalPayload* external_frame_payload(const VideoFrameBuffer& buffer);

}  // namespace livekit_ffi
