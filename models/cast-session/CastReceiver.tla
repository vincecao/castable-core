---------------------------- MODULE CastReceiver ----------------------------
\* The receiver's cast session: senders (phone apps) set URLs, press
\* play/pause/stop; the player loads media asynchronously and can fail.
\* Fixed = FALSE models the naive transport design, Fixed = TRUE the planned one.
\*
\* Ownership is part of the transition relation: a valid load takes over and
\* names its sender as owner; only the owner controls the cast, except that an
\* ownerless cast is communal; an identified owner's disconnect releases it.
EXTENDS Naturals, FiniteSets

CONSTANT Fixed
Media == {1, 2, 3}       \* 3 is not admissible web media
Casts == {1, 2}          \* two valid casts in a row (cast 2 replaces cast 1)
Senders == {"dlna", "first", "second"}
IdentifiedSenders == {"first", "second"}  \* DLNA has no connection identity to drop
NoOwner == "none"

VARIABLES
  uri,       \* current AVTransportURI (0 = none)
  state,     \* TransportState reported to senders
  inflight,  \* casts the player is still loading
  shown,     \* cast whose media is on screen (0 = none)
  playing,   \* is the player actually playing
  asked,     \* a controller pressed Play for the current cast and has not paused/stopped since
  owner,     \* sender whose valid load is current (NoOwner = ownerless, communal)
  sent       \* valid casts already admitted (bounds the model)

vars == <<uri, state, inflight, shown, playing, asked, owner, sent>>

States == {"NoMedia", "Stopped", "Transitioning", "Playing", "Paused"}

TypeOK ==
  /\ uri \in {0} \cup Media
  /\ state \in States
  /\ inflight \subseteq Media
  /\ shown \in {0} \cup Media
  /\ playing \in BOOLEAN
  /\ asked \in BOOLEAN
  /\ owner \in {NoOwner} \cup Senders
  /\ sent \subseteq Media

Init ==
  /\ uri = 0 /\ state = "NoMedia" /\ inflight = {} /\ shown = 0
  /\ playing = FALSE /\ asked = FALSE /\ owner = NoOwner /\ sent = {}

\* A cast is communal when it has no owner. Otherwise exactly its owner controls it;
\* other senders can still take over by loading valid media of their own.
CanControl(s) == owner = NoOwner \/ owner = s

\* Sender s sends SetAVTransportURI for a new cast. Values outside Casts model
\* media admission rejects: they have no transition and can never reach the player.
\* A valid load takes over from any owner and names s as the next owner.
SenderCasts(s, c) ==
  /\ c \in Casts
  /\ c \notin sent
  /\ sent' = sent \cup {c}
  /\ uri' = c
  /\ state' = "Transitioning"
  /\ asked' = FALSE
  /\ owner' = s
  /\ IF Fixed
       THEN /\ inflight' = {c}          \* cancel any older load
            /\ shown' = 0 /\ playing' = FALSE
       ELSE /\ inflight' = inflight \cup {c}
            /\ UNCHANGED <<shown, playing>>

\* Sender s sends Play.
SenderPlays(s) ==
  /\ CanControl(s)
  /\ uri # 0
  /\ state # "Playing"
  /\ asked' = TRUE
  /\ UNCHANGED <<uri, owner, sent>>
  /\ IF shown = uri /\ uri \notin inflight
       THEN /\ playing' = TRUE /\ state' = "Playing"
            /\ UNCHANGED <<inflight, shown>>
       ELSE IF Fixed
         THEN /\ state' = "Transitioning"   \* remember the Play; reload if needed
              /\ inflight' = {uri}
              /\ UNCHANGED <<shown, playing>>
         ELSE UNCHANGED <<state, inflight, shown, playing>>  \* 701: rejected

SenderPauses(s) ==
  /\ CanControl(s)
  /\ state = "Playing"
  /\ playing' = FALSE /\ state' = "Paused" /\ asked' = FALSE
  /\ UNCHANGED <<uri, owner, sent, inflight, shown>>

SenderStops(s) ==
  /\ CanControl(s)
  /\ uri # 0
  /\ state \notin {"Stopped", "NoMedia"}
  /\ playing' = FALSE /\ state' = "Stopped" /\ asked' = FALSE
  /\ inflight' = IF Fixed THEN {} ELSE inflight
  /\ UNCHANGED <<uri, owner, sent, shown>>

\* Dropping an identified connection releases only its current ownership claim.
\* Playback continues; with owner = NoOwner the cast is communal again. A disconnect
\* from a sender already replaced by a takeover has no transition, which is the
\* model's no-op. DLNA's shared anonymous owner has no connection identity and so
\* has no Disconnect action.
Disconnect(s) ==
  /\ owner = s
  /\ owner' = NoOwner
  /\ UNCHANGED <<uri, state, inflight, shown, playing, asked, sent>>

LoadDone(c) ==
  /\ c \in inflight
  /\ inflight' = inflight \ {c}
  /\ shown' = c
  /\ UNCHANGED <<uri, owner, sent, asked>>
  /\ IF Fixed /\ asked
       THEN playing' = TRUE /\ state' = "Playing"
       ELSE playing' = FALSE /\ state' = "Stopped"

LoadFails(c) ==
  /\ c \in inflight
  /\ inflight' = inflight \ {c}
  /\ UNCHANGED <<uri, owner, sent, shown, playing>>
  /\ IF Fixed
       THEN state' = "Stopped" /\ asked' = FALSE
       ELSE UNCHANGED <<state, asked>>

VideoEnds ==
  /\ playing
  /\ playing' = FALSE /\ state' = "Stopped" /\ asked' = FALSE
  /\ UNCHANGED <<uri, owner, sent, inflight, shown>>

Next ==
  \/ \E s \in Senders, c \in Media : SenderCasts(s, c)
  \/ \E s \in Senders : SenderPlays(s)
  \/ \E s \in Senders : SenderPauses(s)
  \/ \E s \in Senders : SenderStops(s)
  \/ \E s \in IdentifiedSenders : Disconnect(s)
  \/ \E c \in Casts : LoadDone(c)
  \/ \E c \in Casts : LoadFails(c)
  \/ VideoEnds

Spec == Init /\ [][Next]_vars

\* ---- Rules the user agrees to ----

\* What senders see matches what is on screen.
ScreenMatchesState == playing <=> state = "Playing"

\* A replaced cast never stays on screen.
NeverShowsOldCast == shown \in {0, uri}

\* If you pressed Play, the video plays once it has loaded.
PlayIsNeverLost == (asked /\ shown = uri /\ uri \notin inflight) => playing

\* "Loading" is shown only while something is really loading.
NeverStuckLoading == state = "Transitioning" => uri \in inflight

\* Media admission is total: nothing invalid is current, sent, loading or shown.
OnlyAdmittedMedia ==
  /\ uri \in {0} \cup Casts
  /\ shown \in {0} \cup Casts
  /\ inflight \subseteq Casts
  /\ sent \subseteq Casts
=============================================================================
