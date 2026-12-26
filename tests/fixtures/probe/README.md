# PropelProbe

The Gate A probe plugin, used by `kvm-it.yml` as the boot ladder and by the restore tests
(`tests/it/`). It is an ordinary Paper plugin with no snapshot awareness:

- `GET :8123/bump`: an `UPDATE` on the SQLite (JNI) connection opened at enable;
- `GET :8123/state`: counters (`binds`, `listenerId`, timer runs and gaps, `watchEvents`,
  nanoTime and wall time since enable);
- `GET :8123/spark`: the bundled spark API and its threads;
- `GET :8123/mspt`, `/bench`, `/benchstatus`: tick times and the MSPT bench (cows + async
  chunk generation);
- `GET :8123/noflush`: takes the console command of Propel's flush plugin away;
- `GET :8123/clock`: `System.currentTimeMillis()` and `System.nanoTime()`;
- `GET :8123/rng`: 16 bytes each of `/dev/urandom`, a `NativePRNG` and a `DRBG` created at
  enable, a `UUID.randomUUID()`, and the next number of what else was seeded before the snapshot:
  a `new Random()`, `Math.random()`, a worker thread's `ThreadLocalRandom`, a new entity's UUID and
  a `new Random(42)`;
- `GET :8123/fonts`: how many pixels a text has in a TTF it loads itself, in `SansSerif`, in
  `Monospaced` and in `Arial`, which the guest doesn't have;
- `GET :8123/dns?host=`: a lookup through the JVM's resolver (and its caches);
- `GET :8123/tls?host=&port=`: a TLS handshake with hostname verification against
  `plugins/PropelProbe/ca.pem`;
- the console command `probe dns <host>…`: logs each lookup, then `[PROBE] dns done`;
- a WatchService on `plugins/LuckPerms` (counted in `watchEvents`).

`build.sh <patched-paper-dir> <out.jar> [arch]` compiles it against Paper's own libraries and
shades sqlite-jdbc (sha256-pinned) with only the guest's native library.
