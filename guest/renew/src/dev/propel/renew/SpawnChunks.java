package dev.propel.renew;

import java.lang.ref.WeakReference;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.List;
import java.util.concurrent.Callable;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/**
 * Keeps the chunks around a player loaded when it leaves, until another one comes.
 *
 * <p>Whoever logs in waits until the chunks around its spawn are loaded, at which the server looks once a
 * tick. So the build has the snapshot's stay loaded, and every server restored from it has them. They are
 * loaded and no more: a chunk that ticks, as one with a plugin's ticket does, is written to and saved by each
 * of those servers, in memory of its own.
 *
 * <p>Once somebody has come, that player keeps its chunks loaded, and all is as on any other server.
 */
final class SpawnChunks {
    /** How long the server may take to load what isn't yet. Guest init waits a little longer. */
    private static final long LOAD_TIMEOUT_MS = 10_000;
    /** How often it is looked whether somebody has come. Nobody waits for that. */
    private static final long LOOK_MS = 1_000;
    /** How long the chunks stay after that: the server gives a player its own one after the other. */
    private static final long MEET_MS = 10_000;

    private final PaperServer paper;

    SpawnChunks(PaperServer paper) {
        this.paper = paper;
    }

    /** Those up to {@code radius} away from where {@code player} stands. One line: how many are loaded. */
    String hold(String player, int radius) throws Exception {
        Object server = paper.get();
        if (server == null) return "err this server's chunks can't be held";
        long deadline = System.nanoTime() + TimeUnit.MILLISECONDS.toNanos(LOAD_TIMEOUT_MS);
        Held held = onItsThread(server, deadline, () -> new Held(server, player, radius));
        Thread watch = new Thread(null, () -> letGo(server, held), "propel-spawn-chunks");
        watch.setDaemon(true);
        watch.start();
        int loaded = onItsThread(server, deadline, held::loaded);
        while (loaded < held.chunks.size() && System.nanoTime() < deadline) {
            Thread.sleep(20);
            loaded = onItsThread(server, deadline, held::loaded);
        }
        return "ok chunks=" + loaded;
    }

    private static <T> T onItsThread(Object server, long deadline, Callable<T> task) throws Exception {
        CompletableFuture<T> done = new CompletableFuture<>();
        ((Executor) server).execute(() -> {
            try {
                done.complete(task.call());
            } catch (Throwable e) {
                done.completeExceptionally(e instanceof InvocationTargetException ? e.getCause() : e);
            }
        });
        try {
            return done.get(Math.max(1, deadline - System.nanoTime()), TimeUnit.NANOSECONDS);
        } catch (ExecutionException e) {
            throw e.getCause() instanceof Exception why ? why : e;
        } catch (TimeoutException e) {
            throw new TimeoutException("the server's thread is busy");
        }
    }

    /** Waits for another player, in the build and in every server restored from its snapshot. */
    private static void letGo(Object server, Held held) {
        try {
            while (!held.somebodyCame()) Thread.sleep(LOOK_MS);
            Thread.sleep(MEET_MS);
            ((Executor) server).execute(() -> {
                try {
                    held.letGo();
                } catch (Exception e) {
                    System.out.println("[propel-renew] the chunks around the spawn stay loaded: " + e);
                }
            });
        } catch (Exception e) {
            System.out.println("[propel-renew] the chunks around the spawn stay loaded: " + e);
        }
    }

    /** By their names, which Paper has kept since Minecraft 1.20.5, but for those of the tickets. */
    private static final class Held {
        final List<int[]> chunks = new ArrayList<>();
        private final Object players;
        private final Method online;
        private final WeakReference<Object> left;
        private final Object source;
        private final Method now;
        private final Method remove;
        private final Object type;
        private final Class<?> position;

        /** On the server's thread, as everything but {@link #somebodyCame}. */
        Held(Object server, String player, int radius) throws ReflectiveOperationException {
            players = call(server, "getPlayerList");
            online = players.getClass().getMethod("getPlayers");
            Object stands = players.getClass().getMethod("getPlayerByName", String.class).invoke(players, player);
            if (stands == null) throw new IllegalStateException(player + " isn't on the server");
            left = new WeakReference<>(stands);
            source = call(call(stands, "level"), "getChunkSource");
            now = source.getClass().getMethod("getChunkNow", int.class, int.class);

            ClassLoader loader = source.getClass().getClassLoader();
            Class<?> types = Class.forName("net.minecraft.server.level.TicketType", true, loader);
            position = Class.forName("net.minecraft.world.level.ChunkPos", true, loader);
            // One that only loads: not saved with the world, without an end, and with no part in what the
            // server does. Paper has tickets of its own for its players.
            type = constant(types, "PLAYER_LOADING", "PLAYER");
            Method add = ticket("addTicketWithRadius", "addRegionTicket");
            remove = ticket("removeTicketWithRadius", "removeRegionTicket");
            int x = (int) call(stands, "getBlockX") >> 4;
            int z = (int) call(stands, "getBlockZ") >> 4;
            for (int dx = -radius; dx <= radius; dx++) {
                for (int dz = -radius; dz <= radius; dz++) chunks.add(new int[] {x + dx, z + dz});
            }
            for (int[] at : chunks) change(add, at);
        }

        int loaded() throws ReflectiveOperationException {
            int loaded = 0;
            for (int[] at : chunks) {
                if (now.invoke(source, at[0], at[1]) != null) loaded++;
            }
            return loaded;
        }

        /** On any thread: Paper's list of players can be read on all of them. */
        boolean somebodyCame() throws ReflectiveOperationException {
            for (Object player : (Iterable<?>) online.invoke(players)) {
                if (player != left.get()) return true;
            }
            return false;
        }

        void letGo() throws ReflectiveOperationException {
            for (int[] at : chunks) change(remove, at);
        }

        /** A radius of 0 is the chunk itself, loaded and not ticking. */
        private void change(Method ticket, int[] at) throws ReflectiveOperationException {
            Object chunk = position.getConstructor(int.class, int.class).newInstance(at[0], at[1]);
            if (ticket.getParameterCount() == 3) {
                ticket.invoke(source, type, chunk, 0);
            } else {
                ticket.invoke(source, type, chunk, 0, chunk);
            }
        }

        /** {@code before} is its name before Minecraft 1.21.5, where a ticket had a key too. */
        private Method ticket(String name, String before) throws NoSuchMethodException {
            for (Method m : source.getClass().getMethods()) {
                Class<?>[] takes = m.getParameterTypes();
                boolean named = m.getName().equals(name) && takes.length == 3
                        || m.getName().equals(before) && takes.length == 4;
                if (named && takes[1] == position && takes[2] == int.class) return m;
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

        private static Object call(Object on, String method) throws ReflectiveOperationException {
            return on.getClass().getMethod(method).invoke(on);
        }
    }
}
