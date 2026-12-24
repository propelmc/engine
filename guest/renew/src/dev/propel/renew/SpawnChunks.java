package dev.propel.renew;

import java.lang.ref.WeakReference;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;
import java.util.concurrent.Callable;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.FutureTask;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * Keeps the chunks where a player comes in loaded when it leaves, until another one comes.
 *
 * <p>Whoever logs in waits until the chunks around its spawn are loaded, at which the server looks once a
 * tick. So the build has the snapshot's stay loaded, and every server restored from it has them. They are
 * loaded and no more: a chunk that ticks, as one with a plugin's ticket does, is written to and saved by each
 * of those servers, in memory of its own.
 *
 * <p>Once somebody has come, that player keeps its chunks loaded, and all is as on any other server.
 */
final class SpawnChunks {
    /** How long the server may take, to load what isn't yet among others. Guest init waits a little longer. */
    private static final long HOLD_TIMEOUT_MS = 5_000;
    /** How often it is looked whether somebody has come. Nobody waits for that. */
    private static final long LOOK_MS = 1_000;
    /** How long the chunks stay after that: the server gives a player its own one after the other. */
    private static final long MEET_MS = 10_000;

    private final PaperServer paper;
    /** What the last call holds, while it does. The next one takes its place, on the server's thread. */
    private volatile Held current;

    SpawnChunks(PaperServer paper) {
        this.paper = paper;
    }

    /**
     * Those up to {@code radius} away from where {@code player} stands, as a plugin may have sent it elsewhere,
     * and from wherever players come in at the first world's spawn. One line: how many, and how many of them are
     * loaded.
     */
    String hold(String player, int radius) throws Exception {
        Object server = paper.get();
        if (server == null) return "err this server's chunks can't be held";
        Executor thread = (Executor) server;
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(HOLD_TIMEOUT_MS);
        Held held = on(thread, deadline, () -> {
            // A server built from another one's snapshot has that one's. A chunk has one such ticket, whoever
            // asks for it, so they can't both stand.
            if (current != null) current.letGo();
            current = null;
            Held taken = new Held(paper, server, player, radius);
            current = taken;
            // Here, and not once this is answered, so that there is never a ticket that nobody takes back.
            Thread watch = new Thread(null, () -> letGoInTime(thread, taken), "propel-spawn-chunks");
            watch.setDaemon(true);
            watch.start();
            return taken;
        });
        int loaded = on(thread, deadline, held::loaded);
        while (loaded < held.chunks.size() && System.nanoTime() < deadline) {
            Thread.sleep(20);
            loaded = on(thread, deadline, held::loaded);
        }
        return "ok chunks=" + held.chunks.size() + " loaded=" + loaded;
    }

    /** What {@code thread} answers. A task that it hasn't begun by the {@code deadline}, it never will. */
    private static <T> T on(Executor thread, long deadline, Callable<T> task) throws Exception {
        FutureTask<T> asked = new FutureTask<>(task);
        thread.execute(asked);
        try {
            return asked.get(Math.max(1, deadline - System.nanoTime()), TimeUnit.NANOSECONDS);
        } catch (ExecutionException e) {
            throw reason(e.getCause()) instanceof Exception why ? why : e;
        } catch (TimeoutException e) {
            asked.cancel(false);
            throw new TimeoutException("the server's thread is busy");
        }
    }

    /** Waits for another player, in the build and in every server restored from its snapshot. */
    private void letGoInTime(Executor thread, Held held) {
        Thread here = Thread.currentThread();
        try {
            while (!held.somebodyCame()) {
                if (current != held) return;
                Thread.sleep(LOOK_MS);
            }
            Thread.sleep(MEET_MS);
            thread.execute(() -> {
                // A server that has stopped has its worlds saved, and runs this on the thread that asks.
                if (Thread.currentThread() == here || current != held) return;
                try {
                    current = null;
                    held.letGo();
                } catch (ReflectiveOperationException e) {
                    stay(e);
                }
            });
        } catch (Exception e) {
            stay(e);
        }
    }

    private static void stay(Exception e) {
        System.out.println("[propel-renew] chunks around the spawn stay loaded: " + reason(e));
    }

    private static Throwable reason(Throwable e) {
        return e instanceof InvocationTargetException ? e.getCause() : e;
    }

    private static Object call(Object on, String method) throws ReflectiveOperationException {
        return on.getClass().getMethod(method).invoke(on);
    }

    /** By their names, which Paper has kept since Minecraft 1.20.5, but for those of a {@link World}. */
    private static final class Held {
        final Set<Chunk> chunks = new LinkedHashSet<>();
        private final Object players;
        private final Method online;
        /** Whoever is there now, plugins' own players too, isn't somebody who came. */
        private final List<WeakReference<Object>> before = new ArrayList<>();

        /** On the server's thread, as everything but {@link #somebodyCame}. */
        Held(PaperServer paper, Object server, String player, int radius) throws ReflectiveOperationException {
            players = call(server, "getPlayerList");
            online = players.getClass().getMethod("getPlayers");
            for (Object there : (Iterable<?>) online.invoke(players)) before.add(new WeakReference<>(there));

            Object stands = players.getClass().getMethod("getPlayerByName", String.class).invoke(players, player);
            if (stands == null) throw new IllegalStateException(player + " isn't on the server");
            Object worlds = paper.type("org.bukkit.Bukkit").getMethod("getWorlds").invoke(null);
            Object first = ((List<?>) worlds).get(0);
            World here = new World(call(call(stands, "level"), "getChunkSource"));
            World spawn = new World(call(call(first, "getHandle"), "getChunkSource"));
            around(here, stands, radius);
            // Anywhere within 10 blocks of it, unless `spawnRadius` is set: in its chunk or one next to that.
            around(spawn.source == here.source ? here : spawn, call(first, "getSpawnLocation"), radius + 1);
            try {
                for (Chunk chunk : chunks) chunk.hold();
            } catch (ReflectiveOperationException e) {
                letGo();
                throw e;
            }
        }

        private void around(World world, Object place, int radius) throws ReflectiveOperationException {
            int x = (int) call(place, "getBlockX") >> 4;
            int z = (int) call(place, "getBlockZ") >> 4;
            for (int dx = -radius; dx <= radius; dx++) {
                for (int dz = -radius; dz <= radius; dz++) chunks.add(new Chunk(world, x + dx, z + dz));
            }
        }

        int loaded() throws ReflectiveOperationException {
            int loaded = 0;
            for (Chunk chunk : chunks) {
                if (chunk.isLoaded()) loaded++;
            }
            return loaded;
        }

        /** On any thread: Paper's list of players can be read on all of them. */
        boolean somebodyCame() throws ReflectiveOperationException {
            for (Object player : (Iterable<?>) online.invoke(players)) {
                if (before.stream().noneMatch(there -> there.get() == player)) return true;
            }
            return false;
        }

        /** All that it can, whatever happens to one. */
        void letGo() throws ReflectiveOperationException {
            ReflectiveOperationException failed = null;
            for (Chunk chunk : chunks) {
                try {
                    chunk.letGo();
                } catch (ReflectiveOperationException e) {
                    failed = e;
                }
            }
            if (failed != null) throw failed;
        }
    }

    private record Chunk(World world, int x, int z) {
        void hold() throws ReflectiveOperationException {
            world.change(world.add, x, z);
        }

        void letGo() throws ReflectiveOperationException {
            world.change(world.remove, x, z);
        }

        boolean isLoaded() throws ReflectiveOperationException {
            return world.loaded.invoke(world.source, x, z) != null;
        }
    }

    /** One world's chunks and its methods for their tickets. */
    private static final class World {
        final Object source;
        final Method add;
        final Method remove;
        final Method loaded;
        private final Object type;

        World(Object source) throws ReflectiveOperationException {
            this.source = source;
            add = method("addTicketWithRadius", "addRegionTicket");
            remove = method("removeTicketWithRadius", "removeRegionTicket");
            loaded = source.getClass().getMethod("getChunkNow", int.class, int.class);
            // One that only loads: not saved with the world, without an end, and with no part in what the
            // server does. Paper has tickets of its own for its players.
            type = constant(add.getParameterTypes()[0], "PLAYER_LOADING", "PLAYER");
        }

        /** A radius of 0 is the chunk itself, loaded and not ticking. */
        void change(Method ticket, int x, int z) throws ReflectiveOperationException {
            Class<?> position = ticket.getParameterTypes()[1];
            Object chunk = position.getConstructor(int.class, int.class).newInstance(x, z);
            if (ticket.getParameterCount() == 3) {
                ticket.invoke(source, type, chunk, 0);
            } else {
                ticket.invoke(source, type, chunk, 0, chunk);
            }
        }

        /** {@code before} is its name before Minecraft 1.21.5, where a ticket had a key too. */
        private Method method(String name, String before) throws NoSuchMethodException {
            for (Method m : source.getClass().getMethods()) {
                Class<?>[] takes = m.getParameterTypes();
                boolean named = m.getName().equals(name) && takes.length == 3
                        || m.getName().equals(before) && takes.length == 4;
                if (named && takes[2] == int.class) return m;
            }
            throw new NoSuchMethodException(name);
        }

        private static Object constant(Class<?> type, String name, String before) throws ReflectiveOperationException {
            try {
                return type.getField(name).get(null);
            } catch (NoSuchFieldException e) {
                return type.getField(before).get(null);
            }
        }
    }
}
