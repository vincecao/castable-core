// The live status screen: a Status, drawn.
import { controlText } from "../control.ts";
import { notFoundHint, thisOs } from "../help.ts";
import { Text } from "ink";
import { memo } from "react";
import type { Status } from "../status.ts";
import Frame from "./Frame.tsx";
import NowPlaying from "./NowPlaying.tsx";
import Problem from "./Problem.tsx";
import Recent from "./Recent.tsx";

function Dashboard({ status, hint }: { status: Status; hint: string }) {
  const { ready } = status;
  if (!ready) {
    return (
      <Frame title="Starting the receiver…" hint={hint}>
        <Problem text={status.problem} />
      </Frame>
    );
  }
  return (
    <Frame title={`“${ready.name}” is ready · phones on the same Wi-Fi can cast now`} hint={hint}>
      <Text dimColor>
        {ready.control === "none" ? "no player, log only" : `player ${ready.player} (${controlText(ready.control)})`} · {ready.url}
      </Text>
      {!status.now && <Text dimColor>{notFoundHint(thisOs)}</Text>}
      <Text> </Text>
      <NowPlaying
        state={status.state}
        now={status.now}
        quality={status.quality}
        position={status.position}
        playerClosed={status.playerClosed}
      />
      <Problem text={status.problem} />
      <Recent lines={status.recent} />
    </Frame>
  );
}

export default memo(Dashboard);
