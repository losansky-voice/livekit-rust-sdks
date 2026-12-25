---
webrtc-sys: patch
libwebrtc: patch
---

Add `external_decoder`, which lets an application decode received H.264 itself and attach its own picture to each frame of a `NativeVideoStream`.
