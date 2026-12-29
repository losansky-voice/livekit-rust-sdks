---
livekit: patch
---

Fix dynacast requests being refused when `LocalVideoTrack::publishing_layers` or `LocalTrackPublication::set_fec_protection` ran at the same moment. A refused request to turn a layer on left subscribers without video.
