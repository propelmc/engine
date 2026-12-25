package dev.propel.load;

import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.logging.Level;
import java.util.logging.Logger;
import org.bukkit.Bukkit;
import org.bukkit.plugin.Plugin;

/**
 * One request, from the files to the answer. It runs on the {@link Listener}'s thread, but for what only
 * the server's may do.
 */
public final class Loading {
    static final Logger LOG = Logger.getLogger("propel-load");

    private static final int MOST_PROBLEMS = 50;

    private Loading() {}

    /**
     * Loads the plugins that are in {@code plugins/} of the directory {@code staged}, with their files.
     * Returns the {@link Answer}, which says too what may be otherwise than after a start. Without that
     * directory nothing is loaded, and the answer is which plugins run.
     *
     * @param kept what one request leaves for the next, in classes that both have: whose the commands were before
     *     the last plugins came ({@link Commands#ofPlugins}). Null: all of them came as the server started.
     */
    public static String load(Path staged, Object[] kept) {
        Internals server;
        Staged request;
        Errors errors;
        try {
            if (Bukkit.getServer() == null || Bukkit.getCurrentTick() == 0) {
                throw new Unable("the server is still starting");
            }
            server = Internals.find();
            if (!Files.exists(staged.resolve("plugins"))) return running(server, before(kept));
            request = Staged.read(staged.resolve("plugins"));
            request.check(server);
            errors = Errors.listen();
        } catch (Refusal e) {
            return Answer.line(Answer.REFUSED, e.getMessage(), e.plugin);
        } catch (Unable e) {
            return Answer.line(Answer.UNABLE, e.getMessage());
        } catch (Exception | LinkageError e) {
            return Answer.line(Answer.UNABLE, e.toString());
        }
        try (errors) {
            LateStart start = new LateStart(server, request, errors);
            request.putInPlace();
            server.onItsThread(start::run);
            letATickPass();
            server.onItsThread(start::check);
            kept[0] = start.theirs();
            return answer(start);
        } catch (Failure e) {
            return Answer.line(Answer.FAILED, e.getMessage(), e.plugin);
        } catch (Throwable e) {
            LOG.log(Level.SEVERE, "Loading plugins came to nothing", e);
            return Answer.line(Answer.BROKEN, e.toString());
        }
    }

    /**
     * Until one whole tick is over since the plugins were enabled: what they left to the server's next
     * tick is done by then, and a snapshot may follow.
     */
    private static void letATickPass() throws InterruptedException {
        int now = Bukkit.getCurrentTick();
        while (Bukkit.getCurrentTick() - now < 2) {
            if (Bukkit.isStopping()) throw new IllegalStateException("the server stops");
            Thread.sleep(5);
        }
    }

    private static String answer(LateStart start) {
        StringBuilder answer = new StringBuilder();
        start.loaded().forEach(p -> answer.append(loaded(p)));
        answer.append(start.shared());
        start.unlike().forEach((what, plugin) -> answer.append(Answer.unlike(plugin, what)));
        start.off().forEach(p -> answer.append(Answer.off(p.getName())));
        start.problems().stream().limit(MOST_PROBLEMS).forEach(p -> answer.append(Answer.problem(p)));
        return answer.append(Answer.OK).toString();
    }

    @SuppressWarnings("unchecked")
    private static Map<String, Map.Entry<String, List<Object>>> before(Object[] kept) {
        return (Map<String, Map.Entry<String, List<Object>>>) kept[0];
    }

    private static String running(Internals server, Map<String, Map.Entry<String, List<Object>>> before) {
        StringBuilder answer = new StringBuilder();
        try {
            // Only there nobody changes the commands meanwhile.
            server.onItsThread(() -> {
                for (Plugin p : server.bukkit.getPluginManager().getPlugins()) {
                    if (p.isEnabled()) answer.append(loaded(p));
                }
                // It isn't among them, but whoever has its jar in plugins/ has it.
                if (Internals.hasOwnSpark()) answer.append(Answer.loaded("spark", "Paper's own"));
                Commands now = new Commands(server);
                now.compare(before);
                answer.append(now.shared());
                now.unlike().forEach((what, plugin) -> answer.append(Answer.unlike(plugin, what)));
                server.bukkit.getScheduler().getActiveWorkers().stream()
                        .map(w -> w.getOwner().getName())
                        .distinct()
                        .forEach(p -> answer.append(Answer.busy(p)));
            });
        } catch (Throwable e) {
            return Answer.line(Answer.BROKEN, e.toString());
        }
        return answer.append(Answer.OK).toString();
    }

    private static String loaded(Plugin p) {
        return Answer.loaded(p.getName(), p.getDescription().getVersion());
    }
}
