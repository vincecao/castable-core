// Compiles the CLI into one executable with bun, so people can run `castable`
// without Node, pnpm or this checkout. Developers keep using `pnpm castable`.
//
//   bun packages/cli/build-bin.ts [--target bun-darwin-arm64] [--outfile dist/castable]
//
// The executable looks for castable-receiver next to itself (see system.ts),
// so ship the two side by side.

import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import pkg from "./package.json" with { type: "json" };

const { values } = parseArgs({
  options: {
    target: { type: "string" },
    outfile: { type: "string", default: "dist/castable" },
  },
});

const result = await Bun.build({
  entrypoints: [fileURLToPath(new URL("./src/cli.tsx", import.meta.url))],
  compile: {
    outfile: values.outfile,
    ...(values.target ? { target: values.target as Bun.Build.CompileTarget } : {}),
  },
  minify: true,
  define: {
    CASTABLE_STANDALONE: "true",
    CASTABLE_VERSION: JSON.stringify(pkg.version),
  },
  plugins: [
    {
      // Ink loads react-devtools-core only when DEV=true; it isn't installed,
      // and a compiled binary resolves every import up front, so stub it.
      name: "no-react-devtools",
      setup(build) {
        build.onResolve({ filter: /^react-devtools-core$/ }, () => ({ path: "react-devtools-core", namespace: "stub" }));
        build.onLoad({ filter: /.*/, namespace: "stub" }, () => ({
          contents: "export default { initialize() {}, connectToDevTools() {} };",
          loader: "js",
        }));
      },
    },
  ],
});

if (!result.success) {
  for (const log of result.logs) console.error(log);
  process.exit(1);
}
console.log(`built ${values.outfile}${values.target ? ` for ${values.target}` : ""}`);
