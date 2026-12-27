# Shared write limit for Agent WeChat 4.18.0

This fork adds one in-memory admission budget to each running HTTP Hub. All accounts,
tokens and local or network clients of that Hub share it. A busy client can use the
whole budget. Restarting the Hub resets it. Independent Hub processes and programs
using the Rust core directly do not share it.

## Configure the Hub

Set these environment variables on the process starting the **fork's daemon**.
The daemon reads them once when it creates the router. Changing an environment
variable in a CLI connected to a running daemon has no effect.

| Variable | Default | Range | Meaning |
| --- | ---: | ---: | --- |
| `AGENT_WECHAT_GLOBAL_WRITES_PER_MINUTE` | 10 | 1–60000 | Maximum admitted requests in any trailing 60 seconds |
| `AGENT_WECHAT_GLOBAL_WRITE_GAP_MS` | 0 | 0–60000 | Optional minimum milliseconds between admissions. Zero allows a burst up to the rolling cap. |

Invalid values log a warning and use the corresponding default. The bounds and
defaults are local workload controls. They are not WeChat service quotas or an
assurance that an account will remain unrestricted.

For example, in PowerShell before launching a build of this fork:

```powershell
$env:AGENT_WECHAT_GLOBAL_WRITES_PER_MINUTE = '10'
$env:AGENT_WECHAT_GLOBAL_WRITE_GAP_MS = '2000'
```

To build the daemon from this branch, use the pinned Rust toolchain and the
[upstream build prerequisites](https://thisnick.github.io/agent-wechat/contribute/build/).

```sh
cargo build --locked --release --manifest-path packages/native-client-rust/Cargo.toml -p wx-native --bin wx
```

The binary is under `packages/native-client-rust/target/release/`. Start only
one daemon per data directory. For testing, use a separate disposable profile.
An installed upstream desktop app still starts its bundled daemon.

## What counts

The unit is a matched HTTP request. The gate runs after authentication and
account alias resolution, before body parsing, queueing or dispatch. Requests
without the route's base permission do not spend quota. Later validation or
payload-specific permission failures, repeated idempotency keys and upstream
refusals still spend one slot. A batch costs one slot regardless of its size.
This limits request admission, not the timing of individual network packets,
background tasks or each item of an already admitted batch.

Covered operations include sends, forwards, recalls, job retries, contact and
label edits, friend requests, group changes, Moments writes, official account
changes, profile updates, favorites, sticker changes, thread settings, reminders,
transfer decisions and explicit unsafe RPC submissions. The latter still require
their original opt-in and dedicated permission. See [the route rules](packages/native-client-rust/crates/wechat-api/src/write_limit.rs).

Reads, health checks, login and logout, cancellation, read receipts, typing
indicators, sync, calls and media preparation or uploads remain available. No
chat text, account identifiers or credentials are stored by the limiter.

## When the budget is exhausted

The daemon responds with HTTP 429 and a `Retry-After` header in whole seconds
rounded up. The response body has the following shape.

```json
{"error":{"code":"global_write_rate_limited"}}
```

A refused request does not enter the queue or extend the wait. There is no
automatic resubmission by the limiter. The wait is the earliest possible
admission if no other caller spends a slot first. A previous submission may
already have succeeded. Check its receipt before resubmitting, and preserve
its idempotency key where supported.

A WeChat security warning or a rejection from the service requires separate
attention. Pause automation and review the warning on the phone. This local
limit does not interpret those messages or lift account restrictions.

## Test without a WeChat account

```sh
cargo test --locked --manifest-path packages/native-client-rust/Cargo.toml -p wechat-api write_limit
```

The tests use synthetic accounts and temporary storage. They cover the rolling
window, concurrent callers, route classification, scoped tokens and account aliases.
