<p align="center">
  <img src="assets/logo.svg" alt="NoetherDB logo" width="200">
</p>

<h1 align="center">NoetherDB</h1>

<p align="center">Ordered key-value database in Rust, focused on low p99 latency and security from the start.</p>

<p align="center"><a href="https://pakenome.github.io/NoetherDB/"><b>See how it works on the site</b></a></p>

<p align="center"><a href="https://github.com/Pakenome/NoetherDB/actions/workflows/ci.yml"><img src="https://github.com/Pakenome/NoetherDB/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI status"></a></p>

<p align="center"><b>English</b> · <a href="README.pt-BR.md">Português</a></p>

> **Status: under development, do not use in production.**
> The storage works as a Rust library. The server does not exist yet, so there is no access over the network, and no login or permissions. The disk format can still change.

## What works today

- `get`, `put`, `delete` and range scans in key order, with separate namespaces.
- A write is confirmed only after it is durable, and reads return only durable data.
- After a crash, the database recovers from the log. If it finds that confirmed data was damaged, it refuses to open instead of hiding the loss.
- With little free space on the disk, writes are refused and reads continue. The [design](docs/design.md#d9-continuous-checkpoint-and-disk-space) explains the limits.
- No `unsafe` in the project's own code.

The tests compare the database with a simple model across simulated crashes, disk failures and concurrent use. A real power cut was not tested, and there are no performance numbers yet: low p99 is the goal, not a measured result.

## Trying the storage

It is not on crates.io. Add it from this repository:

```toml
[dependencies]
noether-storage = { git = "https://github.com/Pakenome/NoetherDB" }
```

```rust,no_run
use std::ops::Bound;
use noether_storage::{Db, Options, Result};

fn main() -> Result<()> {
    let db = Db::open("my-data", Options::default())?;
    let users = match db.namespace(b"users")? {
        Some(users) => users,
        None => db.create_namespace(b"users")?,
    };

    // Returns only after the data is durable.
    users.put(b"ana", b"1")?;
    users.put(b"bia", b"2")?;
    assert_eq!(users.get(b"ana")?, Some(b"1".to_vec()));

    // Up to 100 items and 1 MiB, in key order.
    let page = users.range_scan(Bound::Included(b"a"), Bound::Unbounded, 100, 1 << 20)?;
    for (key, value) in &page.items {
        println!("{} bytes, {} bytes", key.len(), value.len());
    }

    db.close()
}
```

A key has up to 512 bytes and a value up to 64 KiB. By default, the database keeps 256 MiB of free space on the disk and uses up to 256 MiB of memory for pages.

## Next steps

1. Measure the latency of the storage.
2. The server: binary protocol, TLS, login and permissions per namespace.
3. The [storage parts still missing](docs/design.md#storage-parts-still-missing).

## Documents

- [Design](docs/design.md): architecture decisions and the reasons behind them
- [Threat model](docs/threat-model.md): what we protect and what is out of scope
- [Security](SECURITY.md): how to report a vulnerability
- [Contributing](CONTRIBUTING.md)

## Crates

| Crate | Role | State |
| --- | --- | --- |
| `noether-storage` | File-backed paged B+ tree with a page cache | Implemented, with [parts missing](docs/design.md#storage-parts-still-missing) |
| `noether-wal` | Write-ahead log with CRC32 and batched fsync | Implemented |
| `noether-server` | Binary TCP protocol and TLS via rustls | Planned |
| `noether-bench` | Constant-rate load generator | Measures the storage; over the network is planned |

## License

Licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
