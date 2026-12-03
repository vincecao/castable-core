// Preloaded by firewalld-flow.test.ts. The CLI picks its OS plan from process.platform and only
// accepts a "y" from a terminal; here the answer comes through a pipe.
Object.defineProperty(process, "platform", { value: "linux" });
Object.defineProperty(process.stdin, "isTTY", { value: true });
