package dev.propel.load;

import java.util.Map;
import java.util.Set;

/**
 * What the agent answers, which guest init reads ({@code load::parse}). When the plugins run, lines of
 * {@link #loaded}, {@link #shared}, {@link #unlike}, {@link #off} and {@link #problem}, and then {@link #OK}. Else one
 * {@link #line} with one of four words, by whether the server is still what it was and whether it is the plugins' doing:
 *
 * <table>
 * <caption>Words</caption>
 * <tr><td>{@link #UNABLE}</td><td>as it was</td><td>not theirs</td></tr>
 * <tr><td>{@link #REFUSED}</td><td>as it was</td><td>theirs</td></tr>
 * <tr><td>{@link #FAILED}</td><td>changed</td><td>theirs</td></tr>
 * <tr><td>{@link #BROKEN}</td><td>changed</td><td>not theirs</td></tr>
 * </table>
 *
 * <p>Only a refusal is in the nature of the plugins. They fail for passing causes too, as an outage while they
 * download.
 */
public final class Answer {
    public static final String UNABLE = "unable";
    public static final String REFUSED = "refused";
    public static final String FAILED = "failed";
    public static final String BROKEN = "broken";
    public static final String OK = "ok\n";

    /** Guest init reads 256 KiB of an answer at most. */
    private static final int MAX_REASON = 2000;

    private static final int MAX_PROBLEM = 500;

    private Answer() {}

    public static String loaded(String name, String version) {
        return "loaded\t" + clean(name) + '\t' + clean(version) + '\n';
    }

    /**
     * A command that more than one plugin has, whose it is if somebody types it, empty for the server's, and how
     * each came to it, which is only there to be compared.
     */
    public static String shared(String command, String has, Map<String, ? extends Set<String>> by) {
        StringBuilder line = new StringBuilder("shared\t" + clean(command) + '\t' + clean(has));
        by.forEach((plugin, how) -> line.append('\t').append(String.join("+", how)).append(' ').append(clean(plugin)));
        return line.append('\n').toString();
    }

    public static String problem(String what) {
        return line("problem", what, MAX_PROBLEM);
    }

    /** What the late {@code plugin} does that makes it another server than a start's. No {@link #problem} too. */
    public static String unlike(String plugin, String what) {
        return line("unlike\t" + clean(plugin), what, MAX_PROBLEM);
    }

    /** A plugin from before that doesn't run, and didn't before. It may at a start, beside the late ones. */
    public static String off(String plugin) {
        return line("off", plugin);
    }

    public static String line(String word, String why) {
        return line(word, why, MAX_REASON);
    }

    /** As above, about that {@code plugin}, which may be null. */
    public static String line(String word, String why, String plugin) {
        String line = line(word, why);
        return plugin == null ? line : line.substring(0, line.length() - 1) + '\t' + clean(plugin) + '\n';
    }

    private static String line(String word, String text, int most) {
        String said = clean(text);
        return word + '\t' + said.substring(0, Math.min(said.length(), most)) + '\n';
    }

    private static String clean(String text) {
        return text.replaceAll("\\p{Cntrl}+", " ");
    }
}
