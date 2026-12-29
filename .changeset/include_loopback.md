---
webrtc-sys: patch
libwebrtc: patch
livekit: patch
---

Add `RtcConfiguration::include_loopback`, which also gathers candidates on loopback interfaces. On Windows, a server that only listens on a loopback address cannot be reached without it.
