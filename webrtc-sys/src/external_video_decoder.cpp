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

#include "livekit/external_video_decoder.h"

#include <atomic>
#include <optional>
#include <utility>

#include "api/make_ref_counted.h"
#include "api/video/encoded_image.h"
#include "api/video/i420_buffer.h"
#include "api/video/video_frame.h"
#include "modules/video_coding/include/video_error_codes.h"
#include "rtc_base/logging.h"
#include "webrtc-sys/src/external_video_decoder.rs.h"

namespace livekit_ffi {

namespace {

// Forwards one stream to a decoder of the application.
class ExternalH264Decoder final : public webrtc::VideoDecoder {
 public:
  explicit ExternalH264Decoder(rust::Box<ExternalDecoder> decoder)
      : decoder_(std::move(decoder)) {}

  bool Configure(const Settings& /* settings */) override {
    // WebRTC may configure a released decoder again; that is a new stream to
    // the application.
    if (!decoder_->is_active()) {
      decoder_ = new_external_h264_decoder();
    }
    return decoder_->is_active();
  }

  int32_t Decode(const webrtc::EncodedImage& image,
                 int64_t /* render_time_ms */) override {
    if (!callback_) {
      return WEBRTC_VIDEO_CODEC_UNINITIALIZED;
    }
    // Only keyframes carry their resolution.
    if (image._encodedWidth > 0 && image._encodedHeight > 0) {
      width_ = image._encodedWidth;
      height_ = image._encodedHeight;
    }

    ExternalDecodeOutput output = decoder_->decode(ExternalDecodeInput{
        rust::Slice<const uint8_t>(image.data(), image.size()),
        image._frameType == webrtc::VideoFrameType::kVideoFrameKey,
        image.RtpTimestamp(), width_, height_});

    switch (output.status) {
      case ExternalDecodeStatus::Frame:
        Deliver(std::move(output));
        return WEBRTC_VIDEO_CODEC_OK;
      case ExternalDecodeStatus::Pending:
        // Not WEBRTC_VIDEO_CODEC_NO_OUTPUT: WebRTC would forget the unit and
        // later drop its frame.
        return WEBRTC_VIDEO_CODEC_OK;
      case ExternalDecodeStatus::NeedsKeyframe:
        return WEBRTC_VIDEO_CODEC_ERROR;
      case ExternalDecodeStatus::Fallback:
        break;
    }
    return WEBRTC_VIDEO_CODEC_FALLBACK_SOFTWARE;
  }

  int32_t RegisterDecodeCompleteCallback(
      webrtc::DecodedImageCallback* callback) override {
    callback_ = callback;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  int32_t Release() override {
    decoder_->release();
    width_ = 0;
    height_ = 0;
    return WEBRTC_VIDEO_CODEC_OK;
  }

  DecoderInfo GetDecoderInfo() const override {
    DecoderInfo info;
    info.implementation_name = "LiveKit external";
    info.is_hardware_accelerated = true;
    return info;
  }

 private:
  void Deliver(ExternalDecodeOutput output) {
    // The callback finds the unit by its RTP timestamp and adds the render
    // time, rotation and packet infos that belong to it.
    webrtc::VideoFrame frame =
        webrtc::VideoFrame::Builder()
            .set_video_frame_buffer(
                webrtc::make_ref_counted<ExternalVideoFrameBuffer>(
                    output.width, output.height, std::move(output.payload)))
            .set_rtp_timestamp(output.rtp_timestamp)
            .build();
    callback_->Decoded(frame, /*decode_time_ms=*/std::nullopt,
                       /*qp=*/std::nullopt);
  }

  rust::Box<ExternalDecoder> decoder_;
  webrtc::DecodedImageCallback* callback_ = nullptr;
  uint32_t width_ = 0;
  uint32_t height_ = 0;
};

}  // namespace

ExternalVideoFrameBuffer::ExternalVideoFrameBuffer(
    int width,
    int height,
    rust::Box<ExternalPayload> payload)
    : width_(width), height_(height), payload_(std::move(payload)) {}

ExternalVideoFrameBuffer::~ExternalVideoFrameBuffer() = default;

webrtc::VideoFrameBuffer::Type ExternalVideoFrameBuffer::type() const {
  return Type::kNative;
}

int ExternalVideoFrameBuffer::width() const {
  return width_;
}

int ExternalVideoFrameBuffer::height() const {
  return height_;
}

webrtc::scoped_refptr<webrtc::I420BufferInterface>
ExternalVideoFrameBuffer::ToI420() {
  // Callers convert whatever buffer they receive and do not expect null.
  static std::atomic<bool> logged{false};
  if (!logged.exchange(true)) {
    RTC_LOG(LS_WARNING) << "ExternalVideoFrameBuffer::ToI420 cannot read an "
                           "externally decoded frame; returning black frames";
  }
  webrtc::scoped_refptr<webrtc::I420Buffer> buffer =
      webrtc::I420Buffer::Create(width_, height_);
  webrtc::I420Buffer::SetBlack(buffer.get());
  return buffer;
}

const ExternalVideoFrameBuffer* ExternalVideoFrameBuffer::FromNative(
    const webrtc::VideoFrameBuffer* buffer) {
  if (!buffer || buffer->type() != webrtc::VideoFrameBuffer::Type::kNative) {
    return nullptr;
  }
  return dynamic_cast<const ExternalVideoFrameBuffer*>(buffer);
}

std::unique_ptr<webrtc::VideoDecoder> CreateExternalH264Decoder() {
  rust::Box<ExternalDecoder> decoder = new_external_h264_decoder();
  if (!decoder->is_active()) {
    return nullptr;
  }
  return std::make_unique<ExternalH264Decoder>(std::move(decoder));
}

const ExternalPayload* external_frame_payload(const VideoFrameBuffer& buffer) {
  const auto* external =
      ExternalVideoFrameBuffer::FromNative(buffer.get().get());
  return external ? &external->payload() : nullptr;
}

}  // namespace livekit_ffi
