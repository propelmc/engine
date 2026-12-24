import java.lang.ref.Reference;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.Channels;
import java.nio.channels.SocketChannel;
import java.security.SecureRandom;
import java.util.ArrayList;
import java.util.List;
import java.util.Map;
import java.util.Random;
import java.util.concurrent.ConcurrentHashMap;
import java.util.concurrent.CountDownLatch;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.random.RandomGenerator;
import java.util.stream.Stream;
import net.minecraft.server.MinecraftServer;
import net.minecraft.server.level.ChunkCache;
import net.minecraft.util.RandomSource;
import net.minecraft.world.entity.Entity;
import net.minecraft.world.level.ChunkPos;

/**
 * Checks the agent in the JDK that it is made for. {@code cargo xtask renew-agent} runs it after
 * each build: {@code java -javaagent:propel-renew-agent.jar=SOCKET RenewCheck SOCKET}.
 *
 * <p>A clone can't be made here. But a generator with a known state can: what it would draw next is
 * computed first, then it must draw something else.
 */
final class RenewCheck {
    /** {@link Random}'s own constants, to compute what comes next. */
    private static final long MULTIPLIER = 0x5DEECE66DL;

    private static int checks;

    private RenewCheck() {}

    public static void main(String[] args) throws Exception {
        String socket = args[0];
        MinecraftServer server = MinecraftServer.getServer();
        unseededButNotSeeded(socket);
        subclasses(socket);
        secureRandoms(socket);
        threads(socket);
        minecraft(socket, server);
        spawnChunks(socket, server);
        garbage(socket);
        busyServer(socket, server); // Last: it leaves the server's thread behind.
        System.out.println("renew check OK: " + checks + " checks");
    }

    /** {@code random} and a second one in the same state, which draws the same from here on. */
    private static Random[] twins(Random random) {
        // A Random's state can't be read, but two of its ints give it away.
        long high = random.nextInt();
        long next = random.nextInt();
        for (long low = 0; low < 1 << 16; low++) {
            long state = (high << 16) + low;
            long after = (state * MULTIPLIER + 0xBL) & ((1L << 48) - 1);
            if ((int) (after >>> 16) == (int) next) return new Random[] {random, new Random(after ^ MULTIPLIER)};
        }
        throw new AssertionError("no state found");
    }

    private static void unseededButNotSeeded(String socket) throws Exception {
        Random[] unseeded = twins(new Random());
        check(unseeded[0].nextLong() == unseeded[1].nextLong(), "the twin draws the same");

        Random constructed = new Random(42);
        Random seededLater = new Random();
        seededLater.setSeed(42);
        Random expected = new Random(42);

        String reply = renew(socket);
        check(reply.matches("ok generators=\\d+ threads=\\d+ server=(renewed|queued)"), reply);

        check(unseeded[0].nextLong() != unseeded[1].nextLong(), "an unseeded Random is renewed");
        long want = expected.nextLong();
        check(constructed.nextLong() == want, "a seed in the constructor is kept");
        check(seededLater.nextLong() == want, "a seed given later is kept");

        // Not only the first time.
        Random[] again = twins(unseeded[0]);
        renew(socket);
        check(again[0].nextLong() != again[1].nextLong(), "it is renewed after the next restore, too");
    }

    private static void subclasses(String socket) throws Exception {
        // One that only adds methods is a Random like any other.
        Random[] plain = twins(new Random() {});
        // CraftBukkit's chunk generation: Random() runs without a seed, but what draws has one.
        class Wrapper extends Random {
            private static final long serialVersionUID = 1;
            private final Random wrapped;

            Wrapper(Random wrapped) {
                this.wrapped = wrapped;
            }

            @Override
            public synchronized void setSeed(long seed) {
                if (wrapped != null) wrapped.setSeed(seed); // Not yet while Random constructs.
            }

            @Override
            protected int next(int bits) {
                return wrapped.nextInt() >>> (32 - bits);
            }
        }
        // A generator of its own, whose state Random() knows nothing of.
        class Xorshift extends Random {
            private static final long serialVersionUID = 1;
            private long state;

            Xorshift(long seed) {
                state = seed;
            }

            @Override
            public synchronized void setSeed(long seed) {
                state = seed;
            }

            @Override
            protected int next(int bits) {
                state ^= state << 13;
                state ^= state >>> 7;
                state ^= state << 17;
                return (int) (state >>> (64 - bits));
            }
        }
        Random wrapper = new Wrapper(new Random(42));
        Random xorshift = new Xorshift(42);
        renew(socket);
        check(plain[0].nextLong() != plain[1].nextLong(), "a subclass is renewed");
        check(wrapper.nextLong() == new Wrapper(new Random(42)).nextLong(), "what a wrapper draws from is kept");
        check(xorshift.nextLong() == new Xorshift(42).nextLong(), "a subclass's own state is kept");
    }

    private static void secureRandoms(String socket) throws Exception {
        // Seeded alike, a SHA1PRNG repeats itself: the caller's wish, which is kept.
        SecureRandom[] seeded = {SecureRandom.getInstance("SHA1PRNG"), SecureRandom.getInstance("SHA1PRNG")};
        for (SecureRandom random : seeded) random.setSeed(7);
        seeded[0].nextLong();
        renew(socket);
        seeded[1].nextLong();
        check(seeded[0].nextLong() == seeded[1].nextLong(), "a seeded SHA1PRNG is kept");

        check(generators(socket, () -> SecureRandom.getInstance("DRBG")) == 1, "a DRBG is renewed");
        check(
                generators(socket, () -> {
                            SecureRandom drbg = SecureRandom.getInstance("DRBG");
                            drbg.setSeed(7);
                            return drbg;
                        })
                        == 1,
                "a DRBG that got more entropy is renewed");
        check(generators(socket, () -> SecureRandom.getInstance("SHA1PRNG")) == 1, "an unseeded SHA1PRNG is renewed");
        check(generators(socket, () -> SecureRandom.getInstance("NativePRNG")) == 0, "the kernel's needs none");
    }

    private interface Maker {
        Random make() throws Exception;
    }

    /** How many more generators are renewed for what {@code maker} makes. */
    private static int generators(String socket, Maker maker) throws Exception {
        int before = count(renew(socket), "generators");
        Random made = maker.make();
        int after = count(renew(socket), "generators");
        Reference.reachabilityFence(made);
        return after - before;
    }

    /** Each draws from a thread of its own, as plugins' worker threads do. */
    private static void threads(String socket) throws Exception {
        int count = 4;
        CountDownLatch ready = new CountDownLatch(count);
        CountDownLatch renewed = new CountDownLatch(1);
        Map<Integer, Long> predicted = new ConcurrentHashMap<>();
        Map<Integer, Long> drawn = new ConcurrentHashMap<>();
        List<Thread> threads = new ArrayList<>();
        for (int i = 0; i < count; i++) {
            int id = i;
            Thread thread = new Thread(() -> {
                // Its state is its first draw's, unmixed: the next one is as many steps away.
                long first = unmix(ThreadLocalRandom.current().nextLong());
                long second = unmix(ThreadLocalRandom.current().nextLong());
                predicted.put(id, second + (second - first));
                ready.countDown();
                try {
                    renewed.await();
                } catch (InterruptedException e) {
                    return;
                }
                drawn.put(id, unmix(ThreadLocalRandom.current().nextLong()));
            });
            thread.setDaemon(true);
            thread.start();
            threads.add(thread);
        }
        ready.await();
        long first = unmix(ThreadLocalRandom.current().nextLong());
        long second = unmix(ThreadLocalRandom.current().nextLong());
        check(
                unmix(ThreadLocalRandom.current().nextLong()) == second + (second - first),
                "what a ThreadLocalRandom draws next is predicted");
        String reply = renew(socket);
        check(count(reply, "threads") > count, reply);
        renewed.countDown();
        for (Thread thread : threads) thread.join();
        for (int i = 0; i < count; i++) check(!predicted.get(i).equals(drawn.get(i)), "thread " + i + " is renewed");
        check(drawn.values().stream().distinct().count() == count, "each with a seed of its own");
        check(RandomGenerator.getDefault().nextLong() != 0, "new generators still work");
    }

    /** The inverse of ThreadLocalRandom's {@code mix64}. */
    private static long unmix(long z) {
        z = (z ^ (z >>> 33)) * inverse(0xc4ceb9fe1a85ec53L);
        z = (z ^ (z >>> 33)) * inverse(0xff51afd7ed558ccdL);
        return z ^ (z >>> 33);
    }

    private static long inverse(long odd) {
        long x = odd;
        for (int i = 0; i < 6; i++) x *= 2 - odd * x;
        return x;
    }

    private static void minecraft(String socket, MinecraftServer server) throws Exception {
        List<Entity.Source> sources = Stream.of(Entity.SHARED_RANDOM, server.random(), server.world.getHandle().random)
                .map(Entity.Source.class::cast)
                .toList();
        List<Long> predicted = new ArrayList<>();
        for (Entity.Source source : sources) {
            predicted.add(source.peek());
            source.seededOn = null;
        }
        String reply = renew(socket);
        check(reply.matches(".* server=(renewed|queued)"), reply);
        server.thread.submit(() -> {}).get();
        for (int i = 0; i < sources.size(); i++) {
            check(sources.get(i).nextLong() != predicted.get(i), "source " + i + " is renewed");
            Thread on = sources.get(i).seededOn;
            check(on != null && on.getName().equals("Server thread"), "source " + i + " on the server's thread: " + on);
        }
        check(Entity.refused == 0, "the entities' generator takes each of Propel's seeds");
        Entity.SHARED_RANDOM.setSeed(1);
        check(Entity.refused == 0, "and still the one that a plugin may give it");
        Entity.SHARED_RANDOM.setSeed(1);
        check(Entity.refused == 1, "but no other");
        renew(socket);
        server.thread.submit(() -> {}).get();
        Entity.SHARED_RANDOM.setSeed(1);
        check(Entity.refused == 2, "nor after a renewal");
    }

    private static void spawnChunks(String socket, MinecraftServer server) throws Exception {
        ChunkCache spawn = server.world.getHandle().getChunkSource();
        ChunkCache lobby = server.lobby.getChunkSource();
        List<MinecraftServer.Player> online = server.getPlayerList().getPlayers();
        check(ask(socket, "hold Warm 1").startsWith("err ") && spawn.held.isEmpty(), "not around nobody");

        // It stands in the chunk (-2, 5); its neighbour (-1, 5) is still to be loaded. The spawn is in (10, -1).
        MinecraftServer.Player warm = new MinecraftServer.Player("Warm", server.lobby, -17, 95);
        online.add(new MinecraftServer.Player("Npc", server.world.getHandle(), 144, 0));
        online.add(warm);
        lobby.slow = new ChunkPos(-1, 5);
        spawn.refused = new ChunkPos(11, 0);
        String reply = ask(socket, "hold Warm 1");
        check(reply.startsWith("err java.lang.IllegalArgumentException"), reply);
        check(spawn.held.isEmpty() && lobby.held.isEmpty(), "all or none: " + spawn.held + lobby.held);
        spawn.refused = null;

        CountDownLatch over = new CountDownLatch(1);
        server.thread.submit(() -> over.await(20, TimeUnit.SECONDS));
        reply = ask(socket, "hold Warm 1");
        check(reply.equals("err java.util.concurrent.TimeoutException: the server's thread is busy"), reply);
        over.countDown();
        server.thread.submit(() -> {}).get();
        check(lobby.held.isEmpty(), "nor later, when nobody waits any more: " + lobby.held);

        // The other one stands next to the spawn, in (9, 0): the 5 x 5 chunks around it are among the spawn's 7 x 7.
        reply = ask(socket, "hold Npc 2");
        check(reply.equals("ok chunks=49 loaded=49") && spawn.held.size() == 49, "each of them once: " + reply);
        reply = ask(socket, "hold Warm 1");
        check(reply.equals("ok chunks=34 loaded=34"), reply);
        check(lobby.held.size() == 9 && spawn.held.size() == 25, "the last one stands, alone: " + lobby.held);
        for (int dx = -2; dx <= 2; dx++) {
            for (int dz = -2; dz <= 2; dz++) {
                boolean near = Math.max(Math.abs(dx), Math.abs(dz)) < 2;
                check(!near || lobby.held.contains(new ChunkPos(-2 + dx, 5 + dz)), "around it: " + lobby.held);
                check(spawn.held.contains(new ChunkPos(10 + dx, -1 + dz)), "around the spawn: " + spawn.held);
            }
        }

        Thread.sleep(1_500);
        online.remove(warm);
        Thread.sleep(1_500);
        check(lobby.held.size() == 9 && spawn.held.size() == 25, "they stay when it has left");
        online.add(new MinecraftServer.Player("Alice", server.lobby, 0, 0));
        Thread.sleep(2_500);
        check(lobby.held.size() == 9 && spawn.held.size() == 25, "and while the next one gets its own");
        for (int i = 0; i < 400 && !(lobby.held.isEmpty() && spawn.held.isEmpty()); i++) Thread.sleep(50);
        check(lobby.held.isEmpty() && spawn.held.isEmpty(), "and are let go then: " + lobby.held + spawn.held);
        check(lobby.elsewhere + spawn.elsewhere == 0, "all of it on the server's thread");
        check(ask(socket, "what").startsWith("err "), "nothing else is answered");
    }

    /** A server makes a generator for one number again and again. */
    private static void garbage(String socket) throws Exception {
        long sum = 0;
        for (int i = 0; i < 2_000_000; i++) sum += new Random().nextInt();
        for (int i = 0; i < 20 && count(renew(socket), "generators") > 100_000; i++) {
            System.gc();
            Thread.sleep(100);
            sum += new Random().nextInt();
        }
        int left = count(renew(socket), "generators");
        check(left <= 100_000, "those that are gone are forgotten, " + left + " left of " + sum);
    }

    private static void busyServer(String socket, MinecraftServer server) throws Exception {
        CountDownLatch over = new CountDownLatch(1);
        server.execute(() -> {
            try {
                over.await();
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        });
        Entity.Source entities = (Entity.Source) Entity.SHARED_RANDOM;
        Entity.Source own = (Entity.Source) server.random();
        own.seededOn = null;
        long entity = entities.peek();
        String reply = renew(socket);
        check(reply.endsWith("server=queued"), reply);
        check(entities.peek() != entity, "the entities' generator doesn't wait for the server");
        check(own.seededOn == null, "the server's own does");

        // One that can't be renewed from here has to wait, but not for long.
        Entity.SHARED_RANDOM = new Entity.TwoNumbers();
        long start = System.nanoTime();
        reply = renew(socket);
        long ms = (System.nanoTime() - start) / 1_000_000;
        check(reply.endsWith("server=busy"), reply);
        check(ms >= 4_000 && ms < 8_000, "it waits for a while: " + ms + " ms");

        over.countDown();
        server.thread.submit(() -> {}).get();
        check(own.seededOn != null, "the server gets to it later");
        Entity.Source other = (Entity.Source) Entity.SHARED_RANDOM;
        check(other.seededOn != null, "and to the one that it was waited for");
        check(renew(socket).endsWith("server=renewed"), "which is waited for again");
        server.thread.shutdownNow();
        check(renew(socket).contains("server=failed: "), "a server that takes no tasks is reported");
    }

    private static String renew(String socket) throws Exception {
        return ask(socket, "renew");
    }

    private static String ask(String socket, String request) throws Exception {
        try (SocketChannel channel = SocketChannel.open(StandardProtocolFamily.UNIX)) {
            channel.connect(UnixDomainSocketAddress.of(socket));
            channel.write(ByteBuffer.wrap((request + "\n").getBytes()));
            return new String(Channels.newInputStream(channel).readAllBytes()).strip();
        }
    }

    private static int count(String reply, String field) {
        return Integer.parseInt(reply.replaceAll(".*\\b" + field + "=(\\d+).*", "$1"));
    }

    private static void check(boolean holds, String what) {
        if (!holds) throw new AssertionError(what);
        checks++;
    }
}
