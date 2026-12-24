# propel-renew-agent

A Java agent that gives every server restored from one snapshot random numbers of its own.

Propel reseeds the guest's kernel after each restore, but a generator in the JVM's heap never asks
the kernel again: it goes on from the snapshot's state, the same in every clone. Without this agent,
the first entity that two clones spawn has the same UUID in both, and shuffled lists and whatever
a plugin draws from `Random` come out the same.

It ships on the runtime rootfs as `/opt/propel/propel-renew-agent.jar`, and every server starts with
it (`-javaagent:…=/run/propel-renew.sock`). After a restore's clock step the host asks guest init
(control `renew_random`), guest init asks the agent through its socket (`renew`), and the agent answers one
line once it is done. No client is let in before that, and the instance's metadata is pushed after it. What
only the server's thread can renew follows when that thread comes around (below).
`propel-engine spawn --no-inject-entropy` skips it.

## What is renewed

| Generator | How |
|---|---|
| `Random` without a seed: `new Random()`, `Math.random()`, `Collections.shuffle` | The constructor reports each to a list of weak references (`Rewriter`, `Unseeded`) |
| `SecureRandom` that keeps its state in the heap (`DRBG`, an unseeded `SHA1PRNG`) | the same |
| `ThreadLocalRandom` of every platform thread, and with it Kotlin's `Random` | `Thread.threadLocalRandomSeed` |
| The counters that new `Random`s, `SplittableRandom`s and `RandomGenerator`s take a seed from | their static fields |
| Paper and Purpur: the generator all entities share, and draw their UUIDs from | its one `long`, at once |
| Paper and Purpur: the server's and each world's | on the server's thread, between two ticks |

After a restore the server's thread is in the middle of a slow tick, so nobody waits for it: the answer
says `server=queued`, and what that tick still draws from the server's or a world's generator repeats.
Where the entities' generator isn't Paper's one `long`, the agent does wait, for up to 5 s.

**A generator that was given a seed is never touched**, in its constructor or by `setSeed`: it is
meant to repeat itself. Among the `SecureRandom`s that is only `SHA1PRNG`: to any other, a seed is one
more source. `NativePRNG`, Java's default `SecureRandom`, reads the kernel's generator and
needs nothing.

## What is not

- A `SplittableRandom` or another `RandomGenerator` that the server held when the snapshot was taken.
- The `ThreadLocalRandom` of a virtual thread that was parked then.
- A `Random` subclass that calls `setSeed` in its own constructor: it counts as seeded.
- A `Random` subclass with a `setSeed` of its own. Where its numbers come from can't be told, and one
  of them is CraftBukkit's, around the generator of a chunk, which the world's seed decides.
- Minecraft's static generators but the entities': among others those for the UUIDs of boss bars and
  for `ItemFactory.enchantItem`. Nor the counter that picks where in a chunk lightning strikes.
- Anything made after another agent has retransformed `java.util.Random`: the JVM then starts from the
  JDK's own class again.
- Fabric's worlds. (An entity there has its own generator, seeded from the clock.)
- Numbers drawn before the snapshot: a `Random` filled a list at startup, and every clone has that
  list.

## What it costs

- `new Random()` takes about 0.3 µs more. Drawing from one costs nothing extra.
- Each is on the list until the collector has found it gone: about 6 ms more of a young collection's
  pause for every 100,000 that were made since the last one.
- Nothing measurable for a restore, as it is done while the server comes back: in a nested VM on an
  Apple M3, load→SLP had a median of 360 ms with the renewal and 367 ms without (30 restores each, in
  turns). IT-2 and IT-8 make the same comparison and fail above 1.3 ×.

If the agent can't install itself or doesn't answer, the server runs all the same, and its log or the
daemon's says so.

## The chunks around the spawn

A server can keep chunks loaded without ticking them, but no command makes it, only code in its JVM. So this
agent does one thing more, for the build of a Paper or Purpur snapshot (control `hold_chunks`,
`SpawnChunks`). While the build's player is on the server, the chunks around it and around the spawn get a
ticket that keeps them loaded, and the first player on a restored server doesn't wait for them. Ten seconds
after one has come, the agent takes the tickets back. It finds the server's own methods by the names that
Paper has kept since Minecraft 1.20.5. Where they are others, it says so, and the build goes on.

## Building

`cargo xtask renew-agent` builds `guest/propel-renew-agent.jar` reproducibly with the pinned Temurin
(`guest/agent/jdk.toml`), runs `check/` with it in that JDK and writes `SHA256`; `--check` (CI)
requires byte identity. `check/` has stand-ins for the few Minecraft classes that the agent looks
for. IT-9 compares two real clones.

The guard agent's jar holds exactly its Gate B sources, so this one is separate.
