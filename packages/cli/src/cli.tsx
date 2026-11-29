// castable: set up and run the receiver from the terminal. The commands are
// in commands/ (meta.ts lists them; `castable help` prints that list).

import { dispatch } from "./commands/index.ts";

process.exitCode = await dispatch(process.argv.slice(2));
