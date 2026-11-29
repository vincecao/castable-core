// The setup wizard: keys into the wizard's reducer; saves on done.
import { memo, useEffect, useReducer, useRef } from "react";
import Wizard from "../components/Wizard.tsx";
import useKeys from "../hooks/useKeys.ts";
import * as sys from "../system.ts";
import { initial, reduce, toToml, type State } from "../wizard.ts";

function Setup({ bin, onDone }: { bin: string; onDone: (start: boolean) => void }) {
  const path = useRef(sys.settingsPath(bin)).current;
  const [state, dispatch] = useReducer(reduce, undefined, (): State =>
    initial(sys.listPlayers(bin), sys.readSettings(path), sys.defaultName(bin)),
  );
  useKeys(dispatch, state.step.kind !== "done");
  // Install the player the wizard asked for, then ask the receiver for players again.
  const installing = state.step.kind === "install" && state.step.status === "running" ? state.step.command : null;
  useEffect(() => {
    if (!installing) return;
    sys
      .installPlayer(installing, (line) => dispatch({ type: "install-output", line }))
      .then((ok) => {
        // The receiver can fail to answer (moved, or broken by the install): that's a failed install, not a hang.
        try {
          dispatch({ type: "install-finished", ok, players: sys.listPlayers(bin) });
        } catch {
          dispatch({ type: "install-finished", ok: false, players: state.choices.filter((c) => c.name !== "log") });
        }
      });
  }, [installing]);
  useEffect(() => {
    if (state.step.kind !== "done") return;
    sys.writeSettings(path, toToml(state.draft));
    onDone(state.step.start);
  }, [state.step]);
  return <Wizard state={state} settingsPath={path} />;
}

export default memo(Setup);
