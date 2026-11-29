// Which screen: prepare the receiver, then set up or run. From the live
// status, `s` opens setup here and comes back to it; `f` and `u` leave the
// screens so cli.tsx can run that command in the plain terminal.
import { useApp, useInput } from "ink";
import { memo, useEffect, useState } from "react";
import Prepare from "./Prepare.tsx";
import Run from "./Run.tsx";
import Setup from "./Setup.tsx";

export type Mode = "setup" | "start";
/** Commands the live status hands to the terminal: they may ask for a password or a yes. */
export type After = "firewall" | "uninstall";
type Phase = Mode | "saved";

interface Props {
  mode: Mode;
  onSaved: () => void;
  onAfter: (after: After) => void;
}

function App({ mode, onSaved, onAfter }: Props) {
  const [bin, setBin] = useState<string | null>(null);
  const [phase, setPhase] = useState<Phase>(mode);
  /** Setup was opened from the live status: Esc on its first step goes back there. */
  const [fromStart, setFromStart] = useState(false);
  const { exit } = useApp();
  // The live status stops the receiver on Ctrl+C itself; every other screen just quits.
  useInput((input, key) => key.ctrl && input === "c" && exit(), { isActive: phase !== "start" });
  useEffect(() => {
    if (phase !== "saved") return;
    onSaved();
    exit();
  }, [phase]);
  if (!bin) return <Prepare onReady={setBin} />;
  switch (phase) {
    case "setup":
      return (
        <Setup
          bin={bin}
          onDone={(start) => setPhase(start ? "start" : "saved")}
          onCancel={fromStart ? () => setPhase("start") : undefined}
        />
      );
    case "start":
      return (
        <Run
          bin={bin}
          onSetup={() => {
            setFromStart(true);
            setPhase("setup");
          }}
          onAfter={onAfter}
        />
      );
    case "saved":
      return null;
  }
}

export default memo(App);
