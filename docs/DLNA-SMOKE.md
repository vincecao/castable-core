# DLNA playback smoke test

Use a Castable receiver build containing the shared playback changes and a physical phone with a DLNA sender app. Record the receiver build and Core commit, receiver OS and device, sender app version, and phone OS and model.

1. Run `scripts/make-sample.sh` and serve the generated pattern with `python3 -m http.server 8000 --directory samples`. Add `http://<fixture-host-LAN-IP>:8000/sample.mp4` as the media source in the sender app. Put the phone, fixture host and receiver on the same test LAN.
2. Discover Castable from the phone and cast the pattern. Confirm moving video and audible tone. Pause from the phone and confirm the receiver position holds. Seek to 15 seconds, resume, and confirm playback advances from the new position. Stop from the phone. Record the result of each step.
3. In Universal, repeat on a Free receiver and a Pro receiver using the same build and media. Check that DLNA playback controls work in both and that the host applies the expected plan treatment. On a build with the second adapter enabled, repeat the same media and controls from that adapter under each plan. On a build with the second adapter disabled, verify it is absent from discovery and repeat DLNA playback and seek.

Anonymous DLNA requests share one controller identity. A second DLNA phone can control the current DLNA cast. The stale-owner check applies to adapters that can identify their connections.

Core CI covers the automated cases in `crates/castable-net/tests/e2e.rs`. The physical sender, Universal plan comparison and enabled/disabled adapter runs need separate results. Record the actual build and device versions alongside each result.
