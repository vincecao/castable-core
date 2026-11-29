// The setup wizard's screens: one per step, picked by the step's kind.
import { controlText } from "../control.ts";
import { Box, Text } from "ink";
import { memo, useEffect, useState } from "react";
import { MOVE_HINT } from "../theme.ts";
import { missingRunner, PORTS, reviewOptions, runnableInstall, type State } from "../wizard.ts";
import Field from "./Field.tsx";
import Frame from "./Frame.tsx";
import List from "./List.tsx";
import Problem from "./Problem.tsx";

const playerNote = (c: State["choices"][number]) =>
  [
    c.recommended && "recommended",
    c.name === "log" ? "no player" : !c.installed ? "not installed" : controlText(c.control),
    c.description,
  ]
    .filter(Boolean)
    .join(" · ");

const FRAMES = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/** A turning wheel: installers don't say how far along they are, so no bar. */
function Spinner() {
  const [i, setI] = useState(0);
  useEffect(() => {
    const t = setInterval(() => setI((n) => (n + 1) % FRAMES.length), 80);
    return () => clearInterval(t);
  }, []);
  return <Text color="cyan">{FRAMES[i]}</Text>;
}

const clock = (s: number) => `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;

/** Seconds since this attempt started, and since `last` last changed: so a silent installer shows as silent. */
function useTimes(last: string, running: boolean) {
  const [now, setNow] = useState(Date.now());
  const [start, setStart] = useState(Date.now());
  // A retry (i) keeps this screen mounted: its clock starts again.
  useEffect(() => {
    if (!running) return;
    const t = Date.now();
    setStart(t);
    setNow(t);
  }, [running]);
  const [changed, setChanged] = useState(Date.now());
  useEffect(() => setChanged(Date.now()), [last]);
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  const seconds = (since: number) => Math.max(0, Math.floor((now - since) / 1000));
  return { elapsed: seconds(start), quiet: seconds(changed) };
}

const QUIET_SECONDS = 60;

function Installing({ step, state }: { step: Extract<State["step"], { kind: "install" }>; state: State }) {
  const { choices, runners, error } = state;
  const running = step.status === "running";
  const { elapsed, quiet } = useTimes(step.last, running);
  // A prebuilt app (a Homebrew cask) to offer instead when this one is compiling.
  const prebuilt = choices.find((c) => c.name !== step.player && runnableInstall(c, runners)?.includes("--cask"));
  return (
    <Frame
      title={`Installing ${step.player}`}
      step="2 of 4"
      hint={running ? "Esc stop · Ctrl+C quit" : "i try again · Enter or Esc back · Ctrl+C quit"}
    >
      <Box gap={1}>
        {running ? <Spinner /> : <Text color="yellow">✗</Text>}
        <Text bold>{step.command}</Text>
        {running && <Text dimColor>{clock(elapsed)}</Text>}
      </Box>
      {running ? (
        <Text dimColor wrap="truncate-end">
          {step.last}
        </Text>
      ) : (
        // What it said last, which usually says why.
        <Box flexDirection="column">
          {step.tail.map((line, i) => (
            <Text key={i} dimColor wrap="truncate-end">
              {line}
            </Text>
          ))}
        </Box>
      )}
      {running && step.building && (
        <Box marginTop={1}>
          <Text color="yellow">
            It's building from source, which can take an hour or more on this computer. Esc stops it
            {prebuilt ? `; ${prebuilt.name} is prebuilt (${prebuilt.install}).` : "."}
          </Text>
        </Box>
      )}
      {running && !step.building && quiet >= QUIET_SECONDS && (
        <Box marginTop={1}>
          <Text color="yellow">
            Nothing new for {clock(quiet)}. It may still be working; Esc stops it, then run {step.command} in a
            terminal to see.
          </Text>
        </Box>
      )}
      <Problem text={error} />
    </Frame>
  );
}

function Wizard({ state, settingsPath, canCancel = false }: { state: State; settingsPath: string; canCancel?: boolean }) {
  const { step, draft, choices, error } = state;
  const cursorPlayer = step.kind === "player" ? choices[step.cursor] : undefined;
  switch (step.kind) {
    case "name":
      return (
        <Frame title="What should phones call this computer?" step="1 of 4" hint={`Type a name · Enter next · ${canCancel ? "Esc back to status" : "Ctrl+C quit"}`}>
          <Field value={step.value} />
          <Text dimColor>It shows in the cast list on phones, like a TV's name.</Text>
          <Problem text={error} />
        </Frame>
      );
    case "player":
      return (
        <Frame
          title="Which player should play casts?"
          step="2 of 4"
          hint={runnableInstall(cursorPlayer, state.runners) ? `i install · ${MOVE_HINT}` : MOVE_HINT}
        >
          <List cursor={step.cursor} items={choices.map((c) => ({ label: c.name, note: playerNote(c), muted: !c.installed }))} />
          <Box marginTop={1} flexDirection="column">
            <Text dimColor>Many streams only play with the headers the phone sent (Referer, User-Agent).</Text>
            <Text dimColor>Pick one whose description says it sends them; the others can fail on those streams.</Text>
          </Box>
          {!error && cursorPlayer && !cursorPlayer.installed && cursorPlayer.install && (
            <Box marginTop={1}>
              {runnableInstall(cursorPlayer, state.runners) ? (
                <Text>
                  Press <Text bold>i</Text> to install {cursorPlayer.name} ({cursorPlayer.install}).
                </Text>
              ) : missingRunner(cursorPlayer, state.runners) ? (
                <Text>
                  Install {cursorPlayer.name}: <Text bold>{cursorPlayer.install}</Text>. {missingRunner(cursorPlayer, state.runners)}{" "}
                  first.
                </Text>
              ) : (
                <Text>
                  Install {cursorPlayer.name}: <Text bold>{cursorPlayer.install}</Text>, then run castable setup again.
                </Text>
              )}
            </Box>
          )}
          {!error && cursorPlayer && !cursorPlayer.installed && cursorPlayer.installNote && (
            <Text dimColor>Note: {cursorPlayer.installNote}.</Text>
          )}
          <Problem text={error} />
        </Frame>
      );
    case "install":
      return <Installing step={step} state={state} />;
    case "port":
      return (
        <Frame title="Which network port?" step="3 of 4" hint={step.typing === null ? MOVE_HINT : "Type digits · Enter next · Esc back"}>
          <List cursor={step.cursor} items={PORTS.map((p) => ({ label: p.label }))} />
          {step.typing !== null && (
            <Box marginTop={1}>
              <Field label="Port:" value={step.typing} />
            </Box>
          )}
          <Problem text={error} />
        </Frame>
      );
    case "review":
      return (
        <Frame title="Ready to save" step="4 of 4" hint={MOVE_HINT}>
          <Box flexDirection="column" marginBottom={1}>
            <Text>
              Name <Text bold>{draft.name}</Text>
            </Text>
            <Text>
              Player <Text bold>{draft.player}</Text>
            </Text>
            <Text>
              Port <Text bold>{draft.port === 0 ? "automatic" : draft.port}</Text>
            </Text>
            <Text dimColor>Saved to {settingsPath}</Text>
          </Box>
          <List cursor={step.cursor} items={reviewOptions.map((label) => ({ label }))} />
        </Frame>
      );
    case "done":
      return null;
    default: {
      const unhandled: never = step;
      return unhandled;
    }
  }
}

export default memo(Wizard);
