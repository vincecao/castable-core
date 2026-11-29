// castable report [FILE] · castable help · castable version: commands that only tell.

import { execFileSync } from "node:child_process";
import { helpText, osName, thisOs as os, windowsWarnings } from "../help.ts";
import * as sys from "../system.ts";
import { receiver, type Run } from "./io.ts";

// The receiver gathers it (it knows this OS's paths); this says where it went.
export const reportCommand: Run = (args) => {
  const bin = receiver();
  if (!bin) return 1;
  const file = execFileSync(bin, ["--report", ...args], { encoding: "utf8" }).trim();
  console.log(`Report written to ${file}`);
  console.log("Check it, then attach it to an issue: https://github.com/vincecao/castable-core/issues/new");
  return 0;
};

export const help: Run = () => {
  const bin = sys.findReceiver();
  const warnings = windowsWarnings(sys.windowsNetworkLines());
  if (warnings.length) {
    console.log(`Found on this ${osName(os)} computer:\n${warnings.map((w) => `  ! ${w}`).join("\n")}\n`);
  }
  console.log(helpText({ os, receiver: bin, port: sys.savedPort(bin) }));
  return 0;
};

export const version: Run = () => {
  console.log(`castable ${sys.version}`);
  return 0;
};
