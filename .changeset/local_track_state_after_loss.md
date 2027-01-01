---
livekit: patch
---

Tell the server the mute state of every local track again after a resume, since a request written to a dead connection was lost without an error. Dispatch `LocalTrackUnpublished` and forget the track when the server takes a local track away, for example with the permission to publish.
