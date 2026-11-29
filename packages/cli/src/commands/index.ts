// The command interface: one runner per command in meta.ts, and the dispatch
// from argv. Each runner is a module of its own; reset and uninstall are
// compositions of the others' primitives.

import { reset, uninstall } from "./cleanup.ts";
import { firewall } from "./firewall.ts";
import { help, reportCommand, version } from "./info.ts";
import type { Run } from "./io.ts";
import { ALIASES, COMMANDS, USAGE, type After, type CommandName } from "./meta.ts";
import { players } from "./players.ts";
import { firstOrStart, screens } from "./screens.tsx";
import * as sys from "../system.ts";

const afterStatus = (after: After): Promise<number> => Promise.resolve(RUNNERS[after]([]));

export const RUNNERS: Readonly<Record<CommandName, Run>> = {
  start: () => screens("start", afterStatus),
  setup: () => screens("setup", afterStatus),
  players,
  firewall,
  reset,
  uninstall,
  report: reportCommand,
  help,
  version,
};

/** Runs argv's command; its exit code. */
export async function dispatch(argv: readonly string[]): Promise<number> {
  const [word = "", ...args] = argv;
  if (word === "") return firstOrStart(afterStatus);
  const name = (ALIASES[word] ?? word) as CommandName;
  if (!COMMANDS.some((c) => c.name === name)) {
    console.error(`Unknown command: ${word}\n${USAGE}\nRun \`castable help\` for what each one does.`);
    return 1;
  }
  // The screens rebuild a stale receiver themselves (Prepare); a terminal command does it here.
  if (name !== "start" && name !== "setup" && name !== "version" && !sys.freshenReceiver()) {
    console.error("The rebuild failed: the lines above say why.");
    return 1;
  }
  return RUNNERS[name](args);
}
