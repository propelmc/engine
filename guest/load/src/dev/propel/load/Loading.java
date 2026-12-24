package dev.propel.load;

import java.nio.file.Path;
import java.util.List;
import org.bukkit.Bukkit;
import org.bukkit.plugin.Plugin;

/**
 * One request, from the files to the answer. It runs on the {@link Listener}'s thread, but for what only
 * the server's may do.
 */
public final class Loading {
    /** Of an answer's lines, guest init reads 16 KiB at most. */
    private static final int MAX_REASON = 2000;

    private Loading() {}

    /**
     * Loads the plugins that are in {@code plugins/} of the directory {@code staged}, with their files.
     * The answer is {@code loaded<TAB>name<TAB>version} for each and then {@code ok}, or one line:
     * {@code refused<TAB>why}, the server being as it was, or {@code failed<TAB>why}.
     */
    public static String load(Path staged) {
        Internals server;
        Staged request;
        try {
            if (Bukkit.getServer() == null || Bukkit.getCurrentTick() == 0) {
                throw new Refusal("the server is still starting");
            }
            server = Internals.find();
            request = Staged.read(staged.resolve("plugins"));
            request.check(server);
        } catch (Exception | LinkageError e) {
            return line("refused", e instanceof Refusal ? e.getMessage() : e.toString());
        }
        try {
            request.putInPlace();
            List<Plugin> loaded = server.onItsThread(new LateStart(server, request));
            letATickPass();
            server.onItsThread(() -> {
                for (Plugin p : loaded) {
                    if (!p.isEnabled()) throw new Failure(p.getName() + " was disabled within a tick");
                }
                return null;
            });
            StringBuilder answer = new StringBuilder();
            for (Plugin p : loaded) {
                String version = clean(p.getDescription().getVersion());
                answer.append(line("loaded", clean(p.getName()) + '\t' + version));
            }
            return answer.append("ok\n").toString();
        } catch (Throwable e) {
            return line("failed", e instanceof Failure ? e.getMessage() : e.toString());
        }
    }

    /**
     * Until one whole tick is over since the plugins were enabled: what they left to the server's next
     * tick is done by then, and a snapshot may follow.
     */
    private static void letATickPass() throws Exception {
        int now = Bukkit.getCurrentTick();
        while (Bukkit.getCurrentTick() - now < 2) {
            if (Bukkit.isStopping()) throw new Failure("the server stops");
            Thread.sleep(5);
        }
    }

    private static String line(String what, String text) {
        String said = what.equals("loaded") ? text : clean(text);
        return what + '\t' + said.substring(0, Math.min(said.length(), MAX_REASON)) + '\n';
    }

    private static String clean(String text) {
        return text.replaceAll("\\p{Cntrl}+", " ");
    }
}
