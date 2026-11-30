import { test } from "node:test";
import assert from "node:assert/strict";
import { appOf, clock, fold, initialStatus } from "../src/status.ts";

// Lines as castable-receiver --log json writes them.
const at = (t: string) => `"timestamp":"2026-11-27T${t}Z"`;
const lines = [
  `{${at("20:54:00")},"level":"INFO","message":"ready","name":"My Mac","player":"mpv","control":"full","url":"http://192.0.2.1:49152/desc.xml","log_file":"/u/.config/castable/logs/receiver.log"}`,
  `{${at("20:54:01")},"level":"INFO","message":"cast from","peer":"192.0.2.20","user_agent":"ExampleCast/1.0 (Linux; Android 14)"}`,
  `{${at("20:54:01")},"level":"INFO","message":"player command","command":"load","gen":1,"url":"https://cdn.example.com/hls/a.m3u8","title":"Sample Movie (Director’s Cut)","host":"cdn.example.com","format":"hls","live":false}`,
  `{${at("20:54:01")},"level":"INFO","message":"transport","from":"NO_MEDIA_PRESENT","to":"TRANSITIONING","gen":1}`,
  `not json at all`,
  `{${at("20:54:03")},"level":"INFO","message":"media info","event":"info","gen":1,"summary":"1080p · 1920×1080 · H.264 · 23.98 fps | AAC · 48 kHz · stereo","decoder":"videotoolbox"}`,
  `{${at("20:54:03")},"level":"INFO","message":"transport","from":"TRANSITIONING","to":"PLAYING","gen":1}`,
  `{${at("20:54:04")},"level":"INFO","message":"player command","command":"seek","to_s":15.0}`,
  `{${at("20:55:05")},"level":"TRACE","message":"player event","event":"progress","gen":1,"position_s":75.5,"duration_s":8400.0}`,
];

test("folds a real cast into the status screen", () => {
  const s = lines.reduce(fold, initialStatus);
  assert.equal(s.ready?.name, "My Mac");
  assert.equal(s.state, "PLAYING");
  assert.deepEqual(s.now, {
    title: "Sample Movie (Director’s Cut)",
    url: "https://cdn.example.com/hls/a.m3u8",
    host: "cdn.example.com",
    format: "hls",
    live: false,
    from: { ip: "192.0.2.20", app: "ExampleCast 1.0" },
  });
  assert.equal(s.quality?.summary, "1080p · 1920×1080 · H.264 · 23.98 fps | AAC · 48 kHz · stereo");
  assert.equal(s.quality?.decoder, "videotoolbox");
  assert.deepEqual(s.position, { secs: 75.5, of: 8400 });
  assert.deepEqual(
    s.recent.map((r) => r.text),
    [
      "cast: Sample Movie (Director’s Cut)",
      "NO_MEDIA_PRESENT → TRANSITIONING",
      "quality: 1080p · 1920×1080 · H.264 · 23.98 fps | AAC · 48 kHz · stereo",
      "TRANSITIONING → PLAYING",
      "→ seek to 0:15",
    ],
  );
  assert.match(s.recent[0]!.at, /^\d\d:\d\d:\d\d$/);
  assert.equal(s.problem, null);
});

test("every control action says where it came from and what changed, with its value", () => {
  const log = (fields: string) => `{${at("21:00:00")},"level":"INFO",${fields}}`;
  const lines = [
    log(`"message":"control","action":"Pause"`),
    log(`"message":"control","action":"SetVolume"`),
    log(`"message":"player command","command":"volume","volume":30`),
    log(`"message":"screen press","command":"volume","gen":1`),
    log(`"message":"player command","command":"volume","volume":35`),
    log(`"message":"player command","command":"mute","muted":true`),
    log(`"message":"player command","command":"mute","muted":false`),
    log(`"message":"player command","command":"rate","rate":1.25`),
    log(`"message":"player command","command":"track","kind":"Subtitle","id":"none"`),
    log(`"message":"player command","command":"track","kind":"Audio","id":"2"`),
    log(`"message":"screen press","command":"sleep_timer","minutes":30`),
    log(`"message":"key does nothing now","key":"seek-forward","reason":"nothing is playing"`),
    log(`"message":"screen press refused","command":"seek","code":"E602","error":"transition_not_available","summary":"that can't be done right now"`),
  ];
  const texts = (ls: string[]) => ls.reduce(fold, initialStatus).recent.map((r) => r.text);
  assert.deepEqual(texts(lines.slice(0, 3)), ["phone: pause", "phone: volume", "→ volume 30"]);
  const s = lines.slice(3).reduce(fold, initialStatus);
  assert.deepEqual(
    s.recent.map((r) => r.text),
    [
      "you: volume",
      "→ volume 35",
      "→ muted",
      "→ sound on",
      "→ speed 1.25×",
      "→ subtitles off",
      "→ audio: track 2",
      "you: sleep timer 30 min",
      "you: seek forward: nothing is playing",
      "can't seek: E602 transition_not_available: that can't be done right now",
    ],
  );
  assert.equal(s.recent.at(-1)?.tone, "warn");
});

test("a new cast clears the last one's quality, position and problem", () => {
  let s = lines.reduce(fold, initialStatus);
  s = fold(s, `{"level":"WARN","message":"player event","event":"load_failed","gen":1,"code":"E404","error":"not_found","detail":"HTTP error 404 Not Found"}`);
  assert.equal(s.problem, "E404 not_found: HTTP error 404 Not Found");
  assert.equal(s.recent.at(-1)?.tone, "warn");
  s = fold(s, lines[2]!);
  assert.deepEqual([s.quality, s.position, s.problem, s.now?.from], [null, null, null, null]);
});

test("any coded error reads the same, with the summary when there's no detail", () => {
  const s = fold(initialStatus, `{"level":"ERROR","message":"can't start the player","code":"E101","error":"player_missing","summary":"the player isn't installed or can't start"}`);
  assert.equal(s.problem, "E101 player_missing: the player isn't installed or can't start");
});

test("refusals and notes show in the list", () => {
  let s = fold(initialStatus, `{"level":"INFO","message":"control refused","action":"Seek","code":"E605","error":"seek_not_supported","summary":"this video can't be seeked (a live stream)"}`);
  assert.equal(s.recent.at(-1)?.text, "refused Seek: E605 seek_not_supported: this video can't be seeked (a live stream)");
  s = fold(s, `{"level":"INFO","message":"note","text":"opened the log"}`);
  assert.deepEqual([s.recent.at(-1)?.text, s.problem], ["opened the log", null]);
  s = fold(s, `{"level":"WARN","message":"note","text":"couldn't write a report"}`);
  assert.equal(s.problem, "couldn't write a report");
});

test("a closed player says how to get it back, until it's open again", () => {
  let s = lines.reduce(fold, initialStatus);
  s = fold(s, `{"level":"INFO","message":"player event","event":"closed","gen":1}`);
  s = fold(s, `{"level":"INFO","message":"transport","from":"PLAYING","to":"STOPPED","gen":1}`);
  assert.equal(s.recent.at(-1)?.text, "PLAYING → STOPPED");
  assert.ok(s.recent.some((r) => r.text === "player closed: press o (or space) to open it again where it was"));
  assert.equal(s.playerClosed, true, "still closed while stopped");
  s = fold(s, `{"level":"INFO","message":"transport","from":"STOPPED","to":"TRANSITIONING","gen":2}`);
  assert.equal(s.playerClosed, false, "reopening");
});

test("a failed load clears the closed banner", () => {
  let s = lines.reduce(fold, initialStatus);
  s = fold(s, `{"level":"INFO","message":"player event","event":"closed","gen":1}`);
  s = fold(s, `{"level":"INFO","message":"transport","from":"PLAYING","to":"STOPPED","gen":1}`);
  assert.equal(s.playerClosed, true, "closed while stopped");
  // The reopen fails: the next play retries from the start, so there is
  // nothing to reopen where it was — and staying stopped must not keep the banner.
  s = fold(s, `{"level":"WARN","message":"player event","event":"load_failed","gen":2,"code":"E404","error":"not_found","detail":"HTTP error 404 Not Found"}`);
  assert.equal(s.playerClosed, false, "a failed load is not a closed player");
  assert.equal(s.problem, "E404 not_found: HTTP error 404 Not Found");
  s = fold(s, `{"level":"INFO","message":"transport","from":"TRANSITIONING","to":"STOPPED","gen":2}`);
  assert.equal(s.playerClosed, false, "still not a closed player");
});

test("helpers", () => {
  assert.equal(appOf("ExampleCast/1.0 (Linux; Android 14)"), "ExampleCast 1.0");
  assert.equal(appOf(""), "");
  assert.equal(clock(724), "12:04");
  assert.equal(clock(3723), "1:02:03");
});
