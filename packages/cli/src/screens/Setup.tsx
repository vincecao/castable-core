// The setup wizard: keys into the wizard's reducer; saves on done.
import { memo, useEffect, useReducer, useRef } from "react";
import Wizard from "../components/Wizard.tsx";
import useKeys from "../hooks/useKeys.ts";
import * as sys from "../system.ts";
import { initial, reduce, toToml, type State } from "../wizard.ts";

function Setup({ bin, onDone }: { bin: string; onDone: (start: boolean) => void }) {
  const path = useRef(sys.settingsPath(bin)).current;
  const [state, dispatch] = useReducer(reduce, undefined, (): State =>
    initial(sys.listPlayers(bin), sys.readSettings(path), sys.defaultName(bin), sys.availableRunners()),
  );
  useKeys(dispatch, state.step.kind !== "done");
  // Install the player the wizard asked for, then ask the receiver for players again.
  const installing = state.step.kind === "install" && state.step.status === "running" ? state.step.command : null;
  useEffect(() => {
    if (!installing) return;
    const before = state.choices.filter((c) => c.name !== "log");
    // Once stopped (Esc), this run may still print and exit for a few seconds: none of it may
    // reach the screen, where a retry with i could already be running.
    let stopped = false;
    const install = sys.installPlayer(installing, (line) => !stopped && dispatch({ type: "install-output", line }));
    install.done
      .then(({ ok, reason }) => {
        if (stopped) return;
        // The receiver can fail to answer (moved, or broken by the install): that's a failed install, not a hang.
        try {
          dispatch({ type: "install-finished", ok, reason, players: sys.listPlayers(bin) });
        } catch (e) {
          const why = `castable-receiver couldn't list players afterwards: ${e instanceof Error ? e.message : e}`;
          dispatch({ type: "install-finished", ok: false, reason: why, players: before });
        }
      })
      .catch((e) => !stopped && dispatch({ type: "install-finished", ok: false, reason: String(e), players: before }));
    // Esc (the step leaves "running") or quitting stops it; after it has exited this does nothing.
    return () => {
      stopped = true;
      install.stop();
    };
  }, [installing]);
  useEffect(() => {
    if (state.step.kind !== "done") return;
    sys.writeSettings(path, toToml(state.draft));
    onDone(state.step.start);
  }, [state.step]);
  return <Wizard state={state} settingsPath={path} />;
}

export default memo(Setup);
