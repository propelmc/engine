package dev.propel.load;

import java.nio.file.Path;
import java.util.List;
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

    /** Guest init reads 256 KiB of an answer at most. */
    private static final int MAX_REASON = 2000;

    private static final int MAX_PROBLEM = 500;
    private static final int MOST_PROBLEMS = 50;

    private Loading() {}

    /**
     * Loads the plugins that are in {@code plugins/} of the directory {@code staged}, with their files.
     * The answer is {@code loaded<TAB>name<TAB>version} for each, {@code problem<TAB>what} for each
     * thing that may be otherwise than after a start, and then {@code ok}. Or it is one line, by whether
     * the server is still what it was and whether it is the plugins' doing:
     *
     * <table>
     * <caption>Words</caption>
     * <tr><td>{@code unable}</td><td>as it was</td><td>not theirs</td></tr>
     * <tr><td>{@code refused}</td><td>as it was</td><td>theirs</td></tr>
     * <tr><td>{@code failed}</td><td>changed</td><td>theirs</td></tr>
     * <tr><td>{@code broken}</td><td>changed</td><td>not theirs</td></tr>
     * </table>
     */
    public static String load(Path staged) {
        Internals server;
        Staged request;
        Errors errors;
        try {
            if (Bukkit.getServer() == null || Bukkit.getCurrentTick() == 0) {
                throw new Unable("the server is still starting");
            }
            server = Internals.find();
            request = Staged.read(staged.resolve("plugins"));
            request.check(server);
            errors = Errors.listen();
        } catch (Refusal e) {
            return line("refused", e.getMessage(), MAX_REASON);
        } catch (Unable e) {
            return line("unable", e.getMessage(), MAX_REASON);
        } catch (Exception | LinkageError e) {
            return line("unable", e.toString(), MAX_REASON);
        }
        try (errors) {
            LateStart start = new LateStart(server, request, errors);
            request.putInPlace();
            server.onItsThread(start::run);
            letATickPass();
            server.onItsThread(start::check);
            return answer(start.loaded(), start.problems());
        } catch (Failure e) {
            return line("failed", e.getMessage(), MAX_REASON);
        } catch (Throwable e) {
            LOG.log(Level.SEVERE, "Loading plugins came to nothing", e);
            return line("broken", e.toString(), MAX_REASON);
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

    private static String answer(List<Plugin> loaded, List<String> problems) {
        StringBuilder answer = new StringBuilder();
        for (Plugin p : loaded) {
            String version = clean(p.getDescription().getVersion());
            answer.append("loaded\t").append(clean(p.getName())).append('\t').append(version).append('\n');
        }
        problems.stream().limit(MOST_PROBLEMS).forEach(p -> answer.append(line("problem", p, MAX_PROBLEM)));
        return answer.append("ok\n").toString();
    }

    private static String line(String word, String text, int most) {
        String said = clean(text);
        return word + '\t' + said.substring(0, Math.min(said.length(), most)) + '\n';
    }

    private static String clean(String text) {
        return text.replaceAll("\\p{Cntrl}+", " ");
    }
}
