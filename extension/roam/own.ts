import {
  arr,
  bool,
  int,
  lit,
  map,
  method,
  nul,
  num,
  obj,
  oneOf,
  opt,
  Server,
  SessionId,
  WorkspaceId,
  type Static,
  str,
  union,
} from "@earendil-works/pi-roam/v1";
import { famulusPlugin } from "./plugin.ts";

export const BridgeStatus = obj({
  available: bool(),
  home: str(),
  foregroundBudgetMs: int(),
  subagentBudgetMs: int(),
  workMode: oneOf("orchestrate", "focus"),
  waitGuard: bool(),
  pollGuard: bool(),
  peerApproval: bool(),
  messagingAvailable: bool(),
  messagingState: str(),
});
export type BridgeStatus = Static<typeof BridgeStatus>;

export const BashRunArgs = obj({
  command: str(),
  cwd: str(),
  timeoutSec: opt(num()),
  runInBackground: opt(bool()),
  foregroundOnly: opt(bool()),
  env: opt(map(str())),
});
export type BashRunArgs = Static<typeof BashRunArgs>;

export const BashRunResult = union([
  obj({
    kind: lit("completed"),
    taskId: str(),
    output: str(),
    truncated: bool(),
    fullOutputPath: opt(str()),
    exitCode: int(),
    signal: opt(str()),
    endReason: opt(str()),
    durationMs: num(),
  }),
  obj({
    kind: lit("backgrounded"),
    taskId: str(),
    output: str(),
    outputPath: str(),
    elapsedMs: num(),
    reason: oneOf("budget", "explicit"),
    queued: bool(),
  }),
  obj({
    kind: lit("unavailable"),
    reason: str(),
  }),
]);
export type BashRunResult = Static<typeof BashRunResult>;

export const MonitorStartArgs = obj({
  command: str(),
  description: str(),
  cwd: str(),
  timeoutMs: opt(int()),
  persistent: opt(bool()),
  dedupWindowMs: opt(int()),
  fingerprintMode: opt(oneOf("exact", "ignore-timestamps")),
  wakeOn: opt(str()),
  stallAfterMs: opt(int()),
});
export type MonitorStartArgs = Static<typeof MonitorStartArgs>;

export const MonitorStartResult = obj({
  taskId: str(),
  timeoutMs: union([int(), nul()]),
  text: str(),
});
export type MonitorStartResult = Static<typeof MonitorStartResult>;

export const TaskItemSummary = obj({
  id: str(),
  kind: str(),
  status: str(),
  title: str(),
  command: opt(str()),
  cwd: opt(str()),
  startedAt: num(),
  endedAt: opt(num()),
  exitCode: opt(union([int(), nul()])),
  signal: opt(str()),
  outputPath: opt(str()),
});
export type TaskItemSummary = Static<typeof TaskItemSummary>;

export const TaskListResult = obj({
  text: str(),
  tasks: arr(TaskItemSummary),
});
export type TaskListResult = Static<typeof TaskListResult>;

export const TaskOutputResult = obj({
  taskId: str(),
  text: str(),
  chunk: str(),
  nextCursor: int(),
  totalSize: int(),
  status: str(),
  exitCode: opt(union([int(), nul()])),
});
export type TaskOutputResult = Static<typeof TaskOutputResult>;

export const TaskStopResult = obj({
  taskId: str(),
  stopped: bool(),
  alreadyEnded: opt(str()),
  text: str(),
});
export type TaskStopResult = Static<typeof TaskStopResult>;

export const PollCheckArgs = obj({
  toolName: str(),
  taskId: opt(str()),
  cursor: opt(int()),
});

export const PollCheckResult = obj({
  block: bool(),
  reason: opt(str()),
  terminate: opt(bool()),
});

export const IntercomSyncArgs = obj({
  name: opt(str()),
  cwd: opt(str()),
  busy: opt(bool()),
});

export const IntercomSendArgs = obj({
  to: str(),
  message: opt(str()),
  summary: opt(str()),
  notifyWhenIdle: opt(bool()),
});

export const IntercomSendResult = obj({
  ok: bool(),
  text: str(),
  targetId: opt(str()),
  targetName: opt(str()),
  status: opt(str()),
});

export const IntercomSessionRow = obj({
  id: str(),
  name: str(),
  harness: str(),
  status: str(),
  cwd: str(),
  isSelf: bool(),
});

export const IntercomListResult = obj({
  text: str(),
  truncated: bool(),
  sessions: arr(IntercomSessionRow),
});

export const FamulusBridge = famulusPlugin.remote("bridge", {
  version: 1,
  params: {},
  hostAddress: () => Server(),
  admission: obj({ session: SessionId }),
  state: {},
  methods: {
    status: method(obj({}), BridgeStatus),
    bashRun: method(BashRunArgs, BashRunResult),
    monitorStart: method(MonitorStartArgs, MonitorStartResult),
    taskList: method(obj({ includeFinished: opt(bool()) }), TaskListResult),
    taskOutput: method(obj({ taskId: str(), cursor: opt(int()), maxBytes: opt(int()) }), TaskOutputResult),
    taskStop: method(obj({ taskId: str(), reason: opt(str()) }), TaskStopResult),
    pollCheck: method(PollCheckArgs, PollCheckResult),
    pollNote: method(
      obj({
        kind: oneOf("user", "assistant", "toolResult", "reset"),
        hasToolCalls: opt(bool()),
        text: opt(str()),
      }),
      obj({ ok: bool() }),
    ),
    intercomSync: method(IntercomSyncArgs, obj({ ok: bool(), messagingState: str() })),
    intercomSend: method(IntercomSendArgs, IntercomSendResult),
    intercomList: method(obj({ query: opt(str()) }), IntercomListResult),
    intercomResolveMentions: method(obj({ text: str() }), obj({ note: opt(str()) })),
  },
});

export type IntercomSyncArgs = Static<typeof IntercomSyncArgs>;

export type IntercomSendArgs = Static<typeof IntercomSendArgs>;

export type IntercomSendResult = Static<typeof IntercomSendResult>;

export type IntercomListResult = Static<typeof IntercomListResult>;

export const FamulusPeerRow = obj({
  id: str(),
  name: str(),
  address: str(),
  host: opt(str()),
  harness: str(),
  status: str(),
  cwd: str(),
});

export const FamulusPeersListResult = obj({
  truncated: bool(),
  peers: arr(FamulusPeerRow),
});

export type FamulusPeerRow = Static<typeof FamulusPeerRow>;

export type FamulusPeersListResult = Static<typeof FamulusPeersListResult>;

export const FamulusPeers = famulusPlugin.remote("peers", {
  version: 1,
  params: { workspace: WorkspaceId },
  hostAddress: () => Server(),
  admission: obj({}),
  state: {},
  methods: {
    list: method(
      obj({
        query: opt(str()),
        excludeSession: opt(SessionId),
      }),
      FamulusPeersListResult,
    ),
  },
});
