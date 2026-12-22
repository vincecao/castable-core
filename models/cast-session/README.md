# Cast session model

A TLA+ model of the receiver's cast session: senders cast, play, pause and
stop; the player loads asynchronously and can fail; a new cast can replace the
old one at any time.

- `naive.cfg` (`Fixed = FALSE`) models a straightforward receiver. It breaks the
  transport rules.
- `fixed.cfg` (`Fixed = TRUE`) models the design implemented in
  `crates/castable-core/src/session.rs`. It passes TLC with 97 distinct states.

| Rule | Meaning |
| --- | --- |
| `ScreenMatchesState` | What senders see matches what is on screen |
| `NeverShowsOldCast` | A replaced cast never stays on screen |
| `PlayIsNeverLost` | If you pressed Play, the video plays once it has loaded |
| `NeverStuckLoading` | "Loading" is shown only while something is really loading |
| `OnlyAdmittedMedia` | Nothing invalid is current, sent, loading or shown |

## Ownership and admission

The sender set is deliberately small: the anonymous DLNA/replay owner plus two
identified connections. That covers every ownership relation; more identified
senders would only add symmetric non-owners.

Ownership is in the transition relation rather than a separate state invariant:

- a valid load takes over from any owner and names its sender as the next owner;
- a transport control is enabled only for the owner, or for every sender while
  `owner = NoOwner` (the ownerless communal state);
- disconnecting an identified sender releases only its current claim; a stale
  owner's disconnect has no transition, which is the model's no-op, and playback
  continues after release;
- the anonymous owner has no connection identity and therefore no disconnect action.

Media value 3 is outside `Casts` and has no load transition, modelling admission
as a gate. The Rust harness checks the concrete refusal (`InvalidArgs`, no state
or ownership change) and canonicalization of accepted media.

`crates/castable-core/tests/session_model.rs` replays each bug path and searches
input sequences up to depth 14 through `Session::sender_command`, the enforcing
entry point. Its `OwnershipMatchesModel` and `OnlyAdmittedMedia` rules join the
four transport rules. Non-owner commands are checked as refusals but never become
search successors, so keeping the original depth stays practical despite the
larger input alphabet.

## Run

Plain TLC (as CI does):

```sh
java -cp tla2tools.jar tlc2.TLC -config fixed.cfg -workers 1 CastReceiver.tla
```

With the statechart skill, to draw the chart and get each bug path:

```sh
statechart CastReceiver.tla --config naive.cfg --view view.mjs --out out-naive
```

The skill needs TLC 1.7.4; newer releases change SANY's XML output.
