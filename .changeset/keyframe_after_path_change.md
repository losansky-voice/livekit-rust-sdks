---
webrtc-sys: patch
libwebrtc: patch
livekit: patch
---

Send a keyframe once the publisher's packets take a new network path, for example after a signal reconnect. Subscribers no longer wait for their own timeout when packets were lost during the ICE restart. Adds `RtpSender::generate_key_frame` and `PeerConnection::on_ice_selected_candidate_pair_change`.
