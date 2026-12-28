---
livekit: patch
---

Fix published video staying off for good when the server's request for it was lost during a signal reconnect. A resume now turns all layers on until the server asks again.
