/*
 * Copyright 2025 LiveKit, Inc.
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

#include "api/video_codecs/video_decoder.h"
#include "api/video_codecs/video_decoder_factory.h"
#include "absl/strings/match.h"

#ifdef LIVEKIT_TEST
#include "rust/cxx.h"
#endif

namespace livekit_ffi {
class VideoDecoderFactory : public webrtc::VideoDecoderFactory {
 public:
  VideoDecoderFactory();
#ifdef LIVEKIT_TEST
  // A platform without any builtin H.264 decoder.
  struct WithoutBuiltinH264 {};
  explicit VideoDecoderFactory(WithoutBuiltinH264)
      : internal_h264_decoder_works_(false) {}
#endif

  std::vector<webrtc::SdpVideoFormat> GetSupportedFormats() const override;

  CodecSupport QueryCodecSupport(const webrtc::SdpVideoFormat& format,
                                 bool reference_scaling) const override;

  std::unique_ptr<webrtc::VideoDecoder> Create(
      const webrtc::Environment& env, const webrtc::SdpVideoFormat& format) override;

 private:
  std::unique_ptr<webrtc::VideoDecoder> CreateBuiltin(
      const webrtc::Environment& env,
      const webrtc::SdpVideoFormat& format) const;

  std::vector<std::unique_ptr<webrtc::VideoDecoderFactory>> factories_;
  const bool internal_h264_decoder_works_;
};

#ifdef LIVEKIT_TEST
// Number of H.264 formats offered on a platform without builtin H.264 decoder.
size_t h264_formats_without_builtin_for_test();
// Decodes two units there, releases and configures the decoder again, and
// decodes a third one. Returns the result codes; empty without a decoder.
rust::Vec<int32_t> decode_h264_without_builtin_for_test();
#endif
}  // namespace livekit_ffi
