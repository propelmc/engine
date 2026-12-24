# junit-ci

A Testcontainers-style JUnit 5 adapter for Propel, on the JDK's `HttpClient` alone (Java 25, no
Unix-socket library): every test gets its own Paper server restored from one snapshot, and the
server is killed when the test ends, pass or fail.

```java
@PropelTest(snapshot = "junit-ci")
class MyPluginTest {
  @Test
  void createsAGroup(PropelInstance server) {
    server.exec("lp creategroup admins", "admins was successfully created");
  }
}
```

- [`propel.toml`](propel.toml) is the snapshot the tests use: Paper 26.3 build 273 with LuckPerms,
  whose `base` group the warmup creates before the snapshot, so every test starts with exactly
  that group.
- `PropelInstance` is one restored server: `host()` (the game port on `127.0.0.1`), `exec(line,
  expect)` for console commands, `shell(argv…)`, `ping()` (a real Server List Ping),
  `timingsMs()`, `kill()`.
- [`junit-platform.properties`](src/test/resources/junit-platform.properties) runs 4 tests at a
  time. At the end of the run the adapter prints each spawn's `api_to_ready`, `load_to_slp` and
  client wall time with their p50 / p95, and writes them to `target/propel-spawn-stats.{txt,json}`
  (`-Dpropel.stats.dir=DIR` moves them).

## Run it

```bash
propel-engine build examples/junit-ci                    # the `junit-ci` snapshot
cd examples/junit-ci && mvn -B test               # Maven 3.9+, JDK 25
```

On a Mac, first run `propel-engine serve` in another terminal, and leave it running. The daemon that
other commands start there by themselves has no HTTP listener, so the tests couldn't reach it.

The adapter talks to `http://127.0.0.1:7171` (`PROPEL_URL` overrides it) with the token from
`PROPEL_API_TOKEN`, else `/var/lib/propel/api-token` (group `propel`), else `~/.propel/api-token`
(macOS). Without a reachable daemon the live tests are **skipped**; with `-Dpropel.required=true` or
`PROPEL_REQUIRED=1` (CI) they fail instead.

In GitHub Actions, the [`setup-engine`](../../.github/actions/setup-engine) action leaves the
daemon running and `PROPEL_API_TOKEN` exported; `kvm-acceptance.yml` runs this example that way
(`mvn -B -ntp -Dpropel.required=true test`). Measured numbers are in
[`docs/acceptance-v0.1.md`](../../docs/acceptance-v0.1.md#examplesjunit-ci).

## Notes

- `@PropelTest` takes `waitCapacityMs` (default 120 s: how long a spawn may queue when every slot
  is busy) and `timeoutMs` (default 30 s: how long it may take to become ready).
- A spawn the client gives up on (a JUnit `@Timeout` interrupt mid-spawn) is not cancelled by the
  daemon; end a CI job with `propel-engine kill --all`.

## License

Apache-2.0, like the rest of `examples/` (see the repository README).
