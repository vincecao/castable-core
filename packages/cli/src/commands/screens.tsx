// castable / castable setup / castable start: the keyboard screens. A key in
// the live status that needs the plain terminal (meta.ts `from: "terminal"`)
// closes the screens; its command runs here, then `back` ones return to it.

import { render } from "ink";
import App, { type Mode } from "../screens/App.tsx";
import * as sys from "../system.ts";
import { pressEnter, type Run } from "./io.ts";
import { info, type After } from "./meta.ts";

export async function screens(mode: Mode, run: (after: After) => Promise<number>): Promise<number> {
  if (!process.stdin.isTTY) {
    console.error("castable needs a terminal for its keyboard screens: run it directly, not piped.");
    return 1;
  }
  let code = 0;
  for (let next: Mode | null = mode; next; ) {
    let saved = false;
    let after: After | null = null;
    // Ctrl+C is handled by the screens, so the receiver can say goodbye first.
    const app = render(<App mode={next} onSaved={() => (saved = true)} onAfter={(a) => (after = a)} />, { exitOnCtrlC: false });
    await app.waitUntilExit();
    next = null;
    if (saved) {
      console.log(" Saved. Run `castable start` when you want phones to find this computer.");
      console.log(" If phones can't find it, check `castable help` before changing network settings.");
    }
    if (!after) break;
    console.log(""); // the last frame stays on screen: start below it
    code = await run(after);
    if (info(after).back) {
      await pressEnter("Press Enter to go back to Castable.");
      next = "start";
      code = 0; // seen and gone back from: castable's exit is the status's, not this command's
    }
  }
  return code;
}

/** No command: set up the first time, else start. */
export const firstOrStart = (run: (after: After) => Promise<number>): ReturnType<Run> => {
  const bin = sys.findReceiver();
  const configured = bin !== null && sys.readSettings(sys.settingsPath(bin)).name !== undefined;
  return screens(configured ? "start" : "setup", run);
};
