# api-demo

Propel's API from a shell, end to end: [`demo.sh`](demo.sh) builds the 3-line
[`propel.toml`](propel.toml) (Paper 26.3 build 273, EULA accepted), then

1. spawns a server with `POST /v1/instances` straight over the daemon's Unix socket
   (`curl --unix-socket /run/propel/propel.sock`; on a Mac `~/.propel/run/propel.sock`) and prints the instance JSON, including
   `timings_ms.api_to_ready`;
2. reads it back over the HTTP listener on `127.0.0.1:7171` with `Authorization: Bearer <token>`
   (and shows the `401` without it): the route Java, Kotlin, Node, Python or `curl` clients use
   without a Unix-socket library;
3. checks the live server with `propel-engine ping` (a real Server List Ping);
4. runs console commands: `propel-engine exec … --expect` and `POST /v1/instances/{id}/exec`;
5. resets it in place with `propel-engine reset` (a fresh copy of the snapshot on the same port);
6. kills it with `propel-engine kill`.

```bash
sudo propel-engine setup            # once per host; then log in again for the `propel` group
examples/api-demo/demo.sh    # DEMO_OUT=dir keeps every response
```

On a Mac, `propel-engine setup` needs no `sudo`, and only a daemon that you run yourself has the HTTP
listener of step 2: leave `propel-engine serve` running in another terminal. Its token is in
`~/.propel/api-token`, where the script finds it.

The first run bakes the server (Paperclip patches it inside a VM, a minute or two); later runs
reuse the cached snapshot. In CI, the [setup-engine](../../.github/actions/setup-engine) action
gives the runner user the socket and exports `PROPEL_API_TOKEN`; `kvm-acceptance.yml` runs this
script on every acceptance run (its output is in [`docs/acceptance-v0.1.md`](../../docs/acceptance-v0.1.md)).

The API itself is documented in [`docs/api-v1.md`](../../docs/api-v1.md), the recipe in
[`docs/recipe.md`](../../docs/recipe.md).

Licensed under the [Apache License, Version 2.0](../../LICENSE-APACHE).
