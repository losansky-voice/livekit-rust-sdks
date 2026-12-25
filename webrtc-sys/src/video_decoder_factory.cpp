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

#include "livekit/video_decoder_factory.h"

#include <algorithm>
#include <utility>

#include <modules/video_coding/codecs/av1/av1_svc_config.h>
#include "api/environment/environment.h"
#include "api/video_codecs/av1_profile.h"
#include "api/video_codecs/sdp_video_format.h"
#include "api/video_codecs/video_decoder_software_fallback_wrapper.h"
#include "livekit/external_video_decoder.h"
#include "livekit/objc_video_factory.h"
#include "media/base/media_constants.h"
#include "modules/video_coding/codecs/h264/include/h264.h"
#include "modules/video_coding/codecs/vp8/include/vp8.h"
#include "modules/video_coding/codecs/vp9/include/vp9.h"
#include "rtc_base/logging.h"
#include "webrtc-sys/src/external_video_decoder.rs.h"

#ifdef LIVEKIT_TEST
#include "api/environment/environment_factory.h"
#include "api/video/encoded_image.h"
#endif

#if defined(RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY)
#include "modules/video_coding/codecs/av1/dav1d_decoder.h"  // nogncheck
#endif

#ifdef WEBRTC_ANDROID
#include "livekit/android.h"
#endif

#if defined(USE_NVIDIA_VIDEO_CODEC)
#include "nvidia/nvidia_decoder_factory.h"
#endif

namespace livekit_ffi {

namespace {
// H264Decoder::IsSupported() only reflects the WEBRTC_USE_H264 build flag;
// desktop prebuilts link an FFmpeg without the H.264 codec, which only
// surfaces when Configure() fails at runtime ("FFmpeg H.264 decoder not
// found"). Probe once so the SDP does not advertise decode support the
// internal decoder cannot deliver.
bool IsInternalH264DecoderAvailable() {
  if (!webrtc::H264Decoder::IsSupported()) {
    RTC_LOG(LS_WARNING) << "Internal H264 decoder not compiled in "
                           "(WEBRTC_USE_H264 off)";
    return false;
  }
  auto decoder = webrtc::H264Decoder::Create();
  if (!decoder) {
    RTC_LOG(LS_WARNING) << "H264Decoder::Create() returned null";
    return false;
  }
  webrtc::VideoDecoder::Settings settings;
  settings.set_codec_type(webrtc::kVideoCodecH264);
  if (!decoder->Configure(settings)) {
    RTC_LOG(LS_WARNING) << "Internal H264 decoder failed to configure; "
                           "FFmpeg likely lacks the H.264 codec";
    return false;
  }
  return true;
}

bool IsH264(const webrtc::SdpVideoFormat& format) {
  return absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName);
}

// Offered when only the application can decode H.264. Not taken from
// webrtc::SupportedH264DecoderCodecs(), which is empty in builds without the
// internal decoder.
std::vector<webrtc::SdpVideoFormat> ExternalH264Formats() {
  std::vector<webrtc::SdpVideoFormat> formats;
  for (webrtc::H264Profile profile :
       {webrtc::H264Profile::kProfileHigh, webrtc::H264Profile::kProfileMain,
        webrtc::H264Profile::kProfileBaseline,
        webrtc::H264Profile::kProfileConstrainedBaseline}) {
    for (const char* packetization_mode : {"1", "0"}) {
      formats.push_back(webrtc::CreateH264Format(
          profile, webrtc::H264Level::kLevel3_1, packetization_mode));
    }
  }
  return formats;
}
}  // namespace

VideoDecoderFactory::VideoDecoderFactory()
    : internal_h264_decoder_works_(IsInternalH264DecoderAvailable()) {
#ifdef __APPLE__
  factories_.push_back(livekit_ffi::CreateObjCVideoDecoderFactory());
#endif

#ifdef WEBRTC_ANDROID
  factories_.push_back(CreateAndroidVideoDecoderFactory());
#endif

#if defined(USE_NVIDIA_VIDEO_CODEC)
  if (webrtc::NvidiaVideoDecoderFactory::IsSupported()) {
    factories_.push_back(std::make_unique<webrtc::NvidiaVideoDecoderFactory>());
  }
#endif

  if (!internal_h264_decoder_works_) {
    RTC_LOG(LS_WARNING) << "Internal H264 decoder is unavailable, "
                           "not advertising its formats";
  }
}

std::vector<webrtc::SdpVideoFormat> VideoDecoderFactory::GetSupportedFormats()
    const {
  std::vector<webrtc::SdpVideoFormat> formats;

  for (const auto& factory : factories_) {
    auto supported_formats = factory->GetSupportedFormats();
    formats.insert(formats.end(), supported_formats.begin(),
                   supported_formats.end());
  }

  formats.push_back(webrtc::SdpVideoFormat(webrtc::kVp8CodecName));
  for (const webrtc::SdpVideoFormat& format :
       webrtc::SupportedVP9DecoderCodecs())
    formats.push_back(format);
  if (internal_h264_decoder_works_) {
    for (const webrtc::SdpVideoFormat& h264_format :
         webrtc::SupportedH264DecoderCodecs()) {
      formats.push_back(h264_format);
    }
  }
  if (has_external_h264_decoder_factory() &&
      std::none_of(formats.begin(), formats.end(), IsH264)) {
    for (const webrtc::SdpVideoFormat& h264_format : ExternalH264Formats()) {
      formats.push_back(h264_format);
    }
  }

  formats.push_back(webrtc::SdpVideoFormat(
      webrtc::SdpVideoFormat::AV1Profile0(),
      webrtc::LibaomAv1EncoderSupportedScalabilityModes()));
  return formats;
}

VideoDecoderFactory::CodecSupport VideoDecoderFactory::QueryCodecSupport(
    const webrtc::SdpVideoFormat& format,
    bool reference_scaling) const {
  if (reference_scaling) {
    webrtc::VideoCodecType codec =
        webrtc::PayloadStringToCodecType(format.name);
    if (codec != webrtc::kVideoCodecVP9 && codec != webrtc::kVideoCodecAV1) {
      return {/*is_supported=*/false, /*is_power_efficient=*/false};
    }
  }

  CodecSupport codec_support;
  codec_support.is_supported = format.IsCodecInList(GetSupportedFormats());
  return codec_support;
}

std::unique_ptr<webrtc::VideoDecoder> VideoDecoderFactory::Create(
    const webrtc::Environment& env, const webrtc::SdpVideoFormat& format) {
  std::unique_ptr<webrtc::VideoDecoder> external =
      IsH264(format) ? CreateExternalH264Decoder() : nullptr;
  std::unique_ptr<webrtc::VideoDecoder> builtin = CreateBuiltin(env, format);
  if (!external) {
    return builtin;
  }
  if (!builtin) {
    return external;
  }
  return webrtc::CreateVideoDecoderSoftwareFallbackWrapper(
      env, std::move(builtin), std::move(external));
}

std::unique_ptr<webrtc::VideoDecoder> VideoDecoderFactory::CreateBuiltin(
    const webrtc::Environment& env,
    const webrtc::SdpVideoFormat& format) const {
  for (const auto& factory : factories_) {
    for (const auto& supported_format : factory->GetSupportedFormats()) {
      if (supported_format.IsSameCodec(format))
        return factory->Create(env, format);
    }
  }

  // IsSameCodec treats H.264 packetization-modes as distinct codecs, so when
  // the SFU sends mode=0 but the platform factory only advertises mode=1 the
  // strict match above fails. Retry with the factory's packetization-mode so
  // only that parameter is relaxed while the profile-level-id check is kept.
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName)) {
    for (const auto& factory : factories_) {
      for (const auto& sf : factory->GetSupportedFormats()) {
        if (!absl::EqualsIgnoreCase(sf.name, webrtc::kH264CodecName))
          continue;
        auto adjusted = format;
        auto it = sf.parameters.find("packetization-mode");
        if (it != sf.parameters.end())
          adjusted.parameters["packetization-mode"] = it->second;
        else
          adjusted.parameters.erase("packetization-mode");
        if (sf.IsSameCodec(adjusted))
          return factory->Create(env, adjusted);
      }
    }
  }

  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp8CodecName))
    return webrtc::CreateVp8Decoder(env);
  if (absl::EqualsIgnoreCase(format.name, webrtc::kVp9CodecName))
    return webrtc::VP9Decoder::Create();
  if (absl::EqualsIgnoreCase(format.name, webrtc::kH264CodecName) &&
      internal_h264_decoder_works_)
    return webrtc::H264Decoder::Create();


#if defined(RTC_DAV1D_IN_INTERNAL_DECODER_FACTORY)
  if (absl::EqualsIgnoreCase(format.name, webrtc::kAv1CodecName)) {
    return webrtc::CreateDav1dDecoder();
  }
#endif


  RTC_LOG(LS_ERROR) << "No VideoDecoder found for " << format.name;
  return nullptr;
}

#ifdef LIVEKIT_TEST
size_t h264_formats_without_builtin_for_test() {
  VideoDecoderFactory factory{VideoDecoderFactory::WithoutBuiltinH264()};
  auto formats = factory.GetSupportedFormats();
  return std::count_if(formats.begin(), formats.end(), IsH264);
}

rust::Vec<int32_t> decode_h264_without_builtin_for_test() {
  class IgnoringCallback final : public webrtc::DecodedImageCallback {
    int32_t Decoded(webrtc::VideoFrame& /* frame */) override { return 0; }
  };

  rust::Vec<int32_t> results;
  VideoDecoderFactory factory{VideoDecoderFactory::WithoutBuiltinH264()};
  auto decoder = factory.Create(webrtc::CreateEnvironment(),
                                ExternalH264Formats().front());
  if (!decoder) {
    return results;
  }

  const uint8_t payload[] = {0, 0, 0, 1, 0x65, 0x88};
  webrtc::EncodedImage image;
  image.SetEncodedData(
      webrtc::EncodedImageBuffer::Create(payload, sizeof(payload)));
  image._frameType = webrtc::VideoFrameType::kVideoFrameKey;

  IgnoringCallback callback;
  webrtc::VideoDecoder::Settings settings;
  settings.set_codec_type(webrtc::kVideoCodecH264);
  decoder->Configure(settings);
  decoder->RegisterDecodeCompleteCallback(&callback);
  results.push_back(decoder->Decode(image, /*render_time_ms=*/0));
  results.push_back(decoder->Decode(image, /*render_time_ms=*/0));
  decoder->Release();
  decoder->Configure(settings);
  results.push_back(decoder->Decode(image, /*render_time_ms=*/0));
  return results;
}
#endif

}  // namespace livekit_ffi
