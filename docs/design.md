# NoetherDB design

**English** · [Português](design.pt-BR.md)

Status: **proposal under review**. The WAL and the storage (D1 to D9, and the disk interface of D16) are implemented, except for the [parts listed below](#storage-parts-still-missing).

NoetherDB is an ordered key-value database focused on low p99 latency under high concurrency, with security built in from the start. The [threat model](threat-model.md) complements this document.

## Phase 1 scope

| Operation | Behavior |
| --- | --- |
| `get(key)` | Returns the value or "not found" |
| `put(key, value)` | Inserts or replaces |
| `delete(key)` | Removes; the response is the same if the key did not exist |
| `range_scan(start, end, limit)` | Range in byte order; `limit` is required |

Keys and values are uninterpreted bytes. An empty key is invalid.

Rules for `range_scan`:

- `start` and `end` are optional. Without `start`, it begins at the first key; without `end`, it runs to the last.
- Each bound states whether it includes or excludes its own key. The default is to include `start` and exclude `end`.
- A `limit` of zero or above the maximum is an error. An empty or inverted range returns an empty list.

`delete` does not report whether the key existed, because that would reveal data to someone who only has write permission.

Out of scope: SQL, replication, multi-operation transactions, encryption at rest (phase 2), and KMS integration.

## Overview

```text
client ──TCP/TLS──> noether-server ──> noether-storage ──> noether-wal
                    protocol,          B+ tree, cache,     log, CRC32,
                    authentication,    checkpoint,         batched fsync
                    authorization      recovery
noether-bench ────> (generates load over the network, like any client)
```

Dependencies point in one direction only. The storage knows nothing about the network or users, and the WAL knows nothing about the tree.

## Decisions

### D1. B+ tree on 4 KiB pages

- **Decision:** a file-backed B+ tree with 4 KiB slotted pages. Large values go to overflow pages.
- **Reason:** reads have a predictable cost and scans are ordered. An LSM tree would write faster, but background compaction competes for the disk and tends to show up in tail latency.
- **Cost:** more random writes and higher write amplification than an LSM tree.

Each page carries its type, its identifier, the LSN of its last change, and a CRC32. The identifier detects a page written to the wrong place.

An overflow value is never changed in place: a new value uses new pages. Each overflow page stores the identity of the write that created it, and the first one lists the others. So that identities do not repeat after a restart, each one combines a 64-bit random number, drawn when the database opens, with a counter. If a read finds an identity other than the expected one, it starts over, so it never mixes parts of two values.

Bitmap pages record which pages are in use. Only operations that add or free pages touch them, one at a time, in a short section without I/O.

### D2. One tree per namespace

- **Decision:** each namespace has its own tree. The root page of each tree never moves: when the root splits, its contents move down to new pages.
- **Reason:** a scan cannot cross into another namespace, not even through a prefix calculation error. A fixed root removes the need for an extra latch on the root pointer.

### D3. Per-page latches, always top-down

- **Decision:** latch coupling. Reads use shared latches. Writes descend with shared latches and take an exclusive latch only on the leaf. If the leaf must be split or removed, the descent restarts with exclusive latches, releasing ancestors as soon as they are safe.
- **Reason:** almost every write affects only the leaf, so the root does not become a bottleneck. A single acquisition order prevents deadlock.
- **Rule:** no page latch is held during a disk read, an `fsync`, or an `.await`. If a page is not in the cache, the operation releases its latches, loads the page, and restarts the descent.

There is no global tree lock. Two shared points remain: the cache table, which is split into partitions, and the reservation of a WAL position, which is a short critical section. Both will be measured.

### D4. Scans without pointers between leaves

- **Decision:** after finishing a leaf, the scan descends again from that leaf's upper bound.
- **Reason:** sibling pointers would require lateral latches, which breaks the order in D3 and complicates page removal.
- **Cost:** one extra descent per leaf, normally entirely in cache.

### D5. Consistency

- `get`, `put`, and `delete` are atomic and linearizable per key.
- **Reads return only durable data.** If the leaf being read has a change still waiting for `fsync`, the response waits with it. The pages above the leaf count too, because removing a leaf changes only them. This also applies to "not found" and to each leaf of a scan.
  - **Reason:** nobody acts on data that would vanish in a crash.
  - **Cost:** read p99 may rise on heavily written pages. This will be measured.
- `range_scan` is **not a snapshot**. Each leaf is read consistently, but concurrent writes may appear in one part of the result and not in another. A key that exists for the whole scan, within the range and the `limit`, appears exactly once.
  - **Reason:** a snapshot requires MVCC, with old versions and garbage collection. That is left for a future phase.

### D6. Redo-only WAL

- **Decision:** every change enters the WAL before it reaches the data file. Each operation produces a single record, even when it splits several pages. The record is valid as a whole or not at all.
- **Reason:** without multi-operation transactions, there is nothing to undo. The record has the bytes that changed in each page and the page's previous LSN, so recovery knows nothing about the tree and refuses a record that does not match the page.
- **Torn pages:** a crash can leave a 4 KiB page half written. For this reason, the first change to each page after the **start** of a checkpoint (D9) writes the whole page to the WAL. This check is repeated when the log position is reserved, so that a checkpoint starting at the same moment is not missed.

### D7. Acknowledge only after fsync, in batches

- **Decision:** the client receives "ok" only after the record is durable. Writes that arrive during an `fsync` join the next batch together. Only one batch is written at a time, with no artificial wait to fill it.
- **Reason:** it shares the cost of `fsync` between clients without adding delay under low load.
- **WAL write or `fsync` failure:** the database stops accepting operations and requires a restart. Retrying `fsync` is not safe, because the operating system may have already discarded the data.
- **Unanswered write:** if the connection drops or the database stops before the "ok", the outcome is **unknown**. The write may or may not appear after a restart. Repeating an identical `put` or `delete` is safe if no other client is writing to the same key.

### D8. Recovery that does not hide corruption

Log format:

- The WAL is split into numbered segments, which are never reused.
- Each batch starts at a multiple of 4 KiB. Its header carries a fixed marker, the database's random identifier, the segment, a sequence number, the length, and the CRC32 of the header and records. The exact layout is in `crates/noether-wal/src/format.rs`.
- A record holds up to 1 MiB and a batch up to 4 MiB. When the next batch is full, new writes wait.

Recovery:

- **Decision:** reading stops at the first invalid batch. The database refuses to start if anything shows that it is not a single interrupted write: another segment after it, more bytes than the batch would take, or the header of a later batch at one of the following multiples of 4 KiB.
- **Reason:** a batch is written, and a segment created, only after everything before it is durable (D7). Anything after the invalid section therefore proves that it had already been acknowledged. Silent truncation would lose data.
- **Incomplete tail:** otherwise, the section is treated as a normal interruption. It is durably discarded, with a warning in the log, before writes are accepted.
- **Limit:** corruption in the last acknowledged batch cannot be told apart from an incomplete tail, and that batch is lost with a warning. The same happens to the last batches, up to 4 MiB in total, if all their headers are damaged. If the end of the log disappears, such as a deleted last segment, the loss is noticed only when it reaches the redo point.
- **Check in the storage:** after a cut, positions (LSNs) are reused. Before accepting writes, the storage checks that no page has an LSN beyond the end of the log. If one does, the cut batch had been acknowledged, and the database refuses to start. This reads the whole data file, so it only happens after a crash: a clean shutdown records where the log ends.

- **Secret identifier:** the database identifier never leaves the server. Without it, a user cannot store bytes that recovery would mistake for a batch.
- **After a failed `fsync`:** the last batch may exist only in the system's cache. Recovery writes it again before accepting new writes.

The alignment makes it possible to find the next batch even when the length is corrupted. The cost is padding in small batches.

### D9. Continuous checkpoint and disk space

- **Start:** the checkpoint records the current WAL position, called the redo point.
- **During:** pages that were already modified at that point are written gradually, at a limited rate. A page goes to disk only after the WAL is durable up to its LSN.
- **End:** after the data file's `fsync`, the redo point is written durably, in one of two alternating slots of the control file. Only then can the segments before it be deleted. Recovery always starts at the last **completed** checkpoint. This `fsync` uses its own handle to the data file: Windows runs one operation at a time on each handle, so on a shared one the `fsync` would hold back page reads.
- **Reason:** writing everything at once creates latency spikes.

Space limits:

- The WAL has a maximum size. Near it, the checkpoint speeds up and new writes are slowed down.
- The database keeps a reserve of free space, on the disks of the data and of the WAL. Reads never depend on it. With less free space than:
  - **the reserve,** the data file stops growing. A `put` that needs a new page returns `DISK_FULL`, unless a `delete` freed one;
  - **half of it,** every `put` returns `DISK_FULL`;
  - **a quarter of it,** `delete` does too, because it also writes to the WAL. The last quarter is for writes already on their way.
- Before refusing for lack of room for the WAL, a write waits for a checkpoint, if there are old segments to remove. The segment in use cannot be removed, so it is limited to 1/16 of the reserve.
- A thread asks the system for the free space, because that can take milliseconds. A write only asks when the last answer is too old or would refuse it.
- Writes in progress count as space already used, because the system may not know about them yet. Each one counts as 128 KiB, so with many of them at once, refusals can start a little earlier.
- **The file grows before its new pages are used**, with real zeros. So a checkpoint never needs more space, and running out while growing only refuses that write. The exception is a crash that loses the growth: the database then opens only when there is space to repeat it.
  - **Cost:** each new page is written twice, and one write in every 64 new pages waits for 256 KiB.
- **Limit:** if other programs use up the whole reserve between two checks (every 100 ms, or 500 ms at worst), a write to the WAL can fail. That stops the database, reads included, until it is reopened. Acknowledged data is not lost. File systems that copy on write, such as Btrfs and ZFS, or that compress, can also need space to overwrite a page.
- Each namespace can have a byte quota.

A leaf is freed only when it becomes empty. This is simpler than merging pages, but it can waste space after many `delete` operations.

#### Storage parts still missing

- Slowing writes down near the WAL limit. Today, they only stop at the limit until the checkpoint finishes.
- Quotas and removal of namespaces.
- Waiting for durability without blocking the thread (D10).

### D10. Tokio for the network, dedicated threads for storage

- **Decision:** Tokio handles connections. Storage access runs on a fixed set of threads with a bounded queue. A full queue returns `BUSY`.
- **No thread blocked on fsync:** after placing the record in the WAL, the thread is free. The response is sent when the log reports that the record is durable. The wait in D5 works the same way.
- **Fair sharing:** each user can occupy at most part of the queue, and each connection has a cap on requests in flight.
- **Reason:** blocking disk I/O inside Tokio would delay unrelated connections. An unbounded queue would trade a visible error for growing latency.

### D11. Binary protocol with explicit limits

- **Decision:** each frame carries its length, version, operation, request identifier and, for data operations, the namespace.
- The frame length is validated before memory is reserved for it. Key and value lengths are validated inside the frame, before any copy.
- A nonexistent namespace and a namespace without permission return the same error.

| Limit | Default |
| --- | --- |
| Key | 512 bytes |
| Value | 64 KiB |
| Frame before authentication | 4 KiB |
| Frame after authentication | 128 KiB |
| Scan `limit` | 1,000 items |
| Connections in total / per IP | 1,024 / 64 |
| Requests in flight per connection | 32 |
| Storage queue / maximum share per user | 1,024 / 256 |
| Deadline for TLS and login | 5 s |
| Deadline to receive a started frame | 10 s |
| Deadline for the client to receive the response | 10 s |
| Idle connection | 5 min |
| WAL | 1 GiB |
| Free space reserve | 256 MiB |
| Page cache | 256 MiB |

The key, value, frame, and scan limits are fixed in phase 1. The others are configurable, and none can be turned off. They are starting points, to be revised with measurements.

A scan response also respects the frame size and may carry fewer items than requested, with a continuation key. The 512-byte limit guarantees several separators per internal page.

### D12. Secure by default

- The server listens on `127.0.0.1`. Any other interface requires an explicit flag **and** TLS configured. Without both, it does not start.
- **TLS on localhost** is optional but recommended on shared machines: without it, the client cannot know whether it is talking to the real server. The client sends a password without TLS only if its user explicitly asks for it.
- There is no default user or password. An initialization command creates the first credential and reads the password from the terminal or a file, never from a command-line argument.
- Without a credential, the server does not start and explains what is missing.
- **Data directory:** on Linux and macOS, it is created with owner-only access, and the server does not start if group or others have access. On Windows, phase 1 does not check permissions: the server says so at startup, and the default directory is inside the user's profile.
- TLS uses rustls, without OpenSSL. The proposed cryptographic provider is `ring`.

### D13. Authentication and authorization

Passwords and login:

- Passwords use Argon2id with a per-user salt. Initial parameters: 19 MiB, 2 iterations, 1 lane. The comparison is the one provided by the crate, in constant time.
- At most 4 verifications run at once, with up to 2 per IP, and a queue of 64 logins. Each connection attempts one login at a time.
- After 5 failures by the same user from the same IP, each new attempt waits longer, up to 30 s. There is no permanent lockout, so an attacker cannot lock someone else's account.
- A nonexistent user also goes through a verification, so that response time does not reveal which names exist.

Permissions:

| Role | Can |
| --- | --- |
| Read on a namespace | `get` and `range_scan` |
| Write on a namespace | `put` and `delete` |
| Namespace administration | Grant and revoke read and write on that namespace |
| Server administration | Create and remove users and namespaces, set quotas, and appoint namespace administrators |

- The default is to deny. No administration role includes reading or writing data.
- An administrator can grant access to themselves. Preventing this would be an illusion, because they could use another account. For this reason, every permission change is explicit and recorded: who made it, for whom, on which namespace, and when.
- The first credential has server administration. The last server administrator cannot be removed.
- The check lives in a single place, before the request reaches the storage.
- Credentials are kept in an internal area that the data API cannot reach.

### D14. Sensitive data in memory and logs

- Passwords and keys use types with `zeroize`. This reduces exposure but does not reach copies made by the operating system, such as swap.
- Sensitive types do not implement a `Debug` that shows their contents. Logs record operation, size, duration, and result, never keys, values, or credentials.

### D15. Restricted `unsafe`

- Every crate forbids `unsafe` in `Cargo.toml`, which covers libraries, executables, and tests. If a measurement ever justifies it, only `noether-storage` may use it, and each block needs a `SAFETY` comment with the justification and the invariant. Clippy enforces the comment.

### D16. Replaceable parts for testing

- **Decision:** disk access in the WAL and the storage goes through a dedicated interface. So does the clock used for deadlines. The protocol parser and configuration validation are functions without I/O.
- **Reason:** this is the only way to simulate a cut in the middle of a write, an `fsync` failure, a full disk, and the loss of data that was not yet durable. Adding it later would be expensive.

## Testing and measurement

- `proptest` compares sequences of operations with a `BTreeMap`.
- Crash tests interrupt writes at varied points and check recovery.
- Authorization tests confirm denial for every operation.
- Malicious input tests and `cargo-fuzz` cover the protocol parser.
- `criterion` measures operations in isolation.
- `noether-bench` generates load at a constant rate and counts latency from the **scheduled** send time. A server pause therefore shows up in the result instead of reducing the load. It reports p50, p99, and p99.9. Until the server exists, it measures the storage directly, in the same process.

No performance number will be published without a reproducible measurement.

## Open questions

1. **p99 target.** The operation, rate, dataset, and reference hardware are still to be defined. The first measurement will serve as a baseline.
2. **Directory permissions on Windows.** How to check ACLs without `unsafe` in the server.
