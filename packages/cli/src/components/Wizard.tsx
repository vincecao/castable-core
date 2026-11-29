// The setup wizard's screens: one per step, picked by the step's kind.
import { controlText } from "../control.ts";
import { Box, Text } from "ink";
import { memo, useEffect, useState } from "react";
import { MOVE_HINT } from "../theme.ts";
import { PORTS, reviewOptions, runnableInstall, type State } from "../wizard.ts";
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

function Wizard({ state, settingsPath }: { state: State; settingsPath: string }) {
  const { step, draft, choices, error } = state;
  const cursorPlayer = step.kind === "player" ? choices[step.cursor] : undefined;
  switch (step.kind) {
    case "name":
      return (
        <Frame title="What should phones call this computer?" step="1 of 4" hint="Type a name · Enter next · Ctrl+C quit">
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
          hint={runnableInstall(cursorPlayer) ? `i install · ${MOVE_HINT}` : MOVE_HINT}
        >
          <List cursor={step.cursor} items={choices.map((c) => ({ label: c.name, note: playerNote(c), muted: !c.installed }))} />
          <Box marginTop={1} flexDirection="column">
            <Text dimColor>Many streams only play with the headers the phone sent (Referer, User-Agent).</Text>
            <Text dimColor>Pick one whose description says it sends them; the others can fail on those streams.</Text>
          </Box>
          {!error && cursorPlayer && !cursorPlayer.installed && cursorPlayer.install && (
            <Box marginTop={1}>
              {runnableInstall(cursorPlayer) ? (
                <Text>
                  Press <Text bold>i</Text> to install {cursorPlayer.name} ({cursorPlayer.install}).
                </Text>
              ) : (
                <Text>
                  Install {cursorPlayer.name}: <Text bold>{cursorPlayer.install}</Text>, then run castable setup again.
                </Text>
              )}
            </Box>
          )}
          <Problem text={error} />
        </Frame>
      );
    case "install":
      return (
        <Frame
          title={`Installing ${step.player}`}
          step="2 of 4"
          hint={step.status === "running" ? "This can take a few minutes · Ctrl+C quit" : "Enter or Esc back · Ctrl+C quit"}
        >
          <Box gap={1}>
            {step.status === "running" ? <Spinner /> : <Text color="yellow">✗</Text>}
            <Text bold>{step.command}</Text>
          </Box>
          <Text dimColor wrap="truncate-end">
            {step.last}
          </Text>
          <Problem text={error} />
        </Frame>
      );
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
