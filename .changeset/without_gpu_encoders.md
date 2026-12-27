---
webrtc-sys: patch
libwebrtc: patch
livekit: patch
---

Add the feature `without-gpu-encoders`, which leaves out the NVENC and VAAPI encoders for applications that bring their own.
