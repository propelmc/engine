package dev.propel.renew;

import java.lang.instrument.Instrumentation;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.CompletableFuture;
import java.util.concurrent.ThreadLocalRandom;
import java.util.concurrent.TimeUnit;
import java.util.concurrent.TimeoutException;

/** Puts the parts together, once per JVM. */
public final class Renewer {
    /**
     * How long the server's thread may take to get to it, where the entities' generator can't be
     * renewed without it. Guest init waits a little longer.
     */
    private static final long SERVER_TIMEOUT_MS = 5_000;

    private final JavaGenerators java;
    private final MinecraftGenerators minecraft;
    private final SpawnChunks chunks;

    private Renewer(Instrumentation inst) throws ReflectiveOperationException {
        java = new JavaGenerators();
        PaperServer paper = new PaperServer(inst);
        minecraft = new MinecraftGenerators(paper);
        chunks = new SpawnChunks(paper);
    }

    public static void install(Instrumentation inst, String socket) throws Exception {
        Module base = Object.class.getModule();
        Set<Module> here = Set.of(Renewer.class.getModule());
        inst.redefineModule(
                base,
                here,
                Map.of(),
                Map.of(
                        "java.lang", here,
                        "java.util", here,
                        "java.util.concurrent", here,
                        "jdk.internal.random", here),
                Set.of(),
                Map.of());
        // Its first use makes a Random, which must not happen inside of Unseeded's own map.
        ThreadLocalRandom.current();
        Class.forName("dev.propel.renew.Unseeded", true, null);
        Renewer renewer = new Renewer(inst);
        Map<String, Integer> sites = Rewriter.run(inst);
        Listener.start(socket, renewer);
        System.out.println("[propel-renew] random generators are renewed after a restore; rewrote " + sites);
    }

    /** One line: what was renewed. */
    String renew() throws Exception {
        // The server's thread is in the middle of a slow tick: it gets there while the rest is done here.
        CompletableFuture<String> server = minecraft.start();
        int generators;
        int threads;
        boolean entities;
        try (Entropy entropy = new Entropy()) {
            entities = minecraft.renewEntities(entropy);
            threads = java.renew(entropy);
            generators = Unseeded.renew(entropy);
        }
        return "ok generators=" + generators + " threads=" + threads + " server=" + resultOf(server, entities);
    }

    /** The server's chunks, which have nothing to do with random numbers, but the build's needs with this agent. */
    String hold(String player, int radius) throws Exception {
        return chunks.hold(player, radius);
    }

    private static String resultOf(CompletableFuture<String> server, boolean entities) throws Exception {
        if (entities && !server.isDone()) {
            // Two servers with the same entities would break a world. The rest can wait for the tick to end.
            server.thenAccept(result -> {
                if (!result.equals("renewed")) System.out.println("[propel-renew] the server's generators: " + result);
            });
            return "queued";
        }
        try {
            return server.get(SERVER_TIMEOUT_MS, TimeUnit.MILLISECONDS);
        } catch (TimeoutException e) {
            return "busy"; // It still gets to it, before anything else that is queued later.
        }
    }
}
