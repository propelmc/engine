import dev.propel.load.Answer;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.Channels;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.lang.instrument.Instrumentation;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;

/**
 * Checks the agent without a server: that it answers, and in the words that guest init knows, that
 * nothing keeps it from the next request, and that until one it is a single thread. {@code cargo xtask
 * load-agent} runs it after each build:
 * {@code java -javaagent:propel-load-agent.jar=SOCKET LoadCheck SOCKET CHECK}, where the directory CHECK
 * is this one. What it does with plugins takes a real server (tests/it).
 */
final class LoadCheck {
    private LoadCheck() {}

    public static void main(String[] args) throws Exception {
        String socket = args[0];
        long threads = Thread.getAllStackTraces().keySet().stream()
                .filter(t -> t.getName().startsWith("propel-load") && t.isDaemon())
                .count();
        check(threads == 1, "one thread, not " + threads);

        ask(socket, ""); // Went away without a word.
        ask(socket, "x".repeat(5000) + "\n"); // Longer than any path.
        String answer = ask(socket, "/srv/late-plugins\n");
        check(answer.equals("unable\tno Minecraft server has started in this JVM\n"), answer);

        // Guest init's own test reads the same file.
        String said = Answer.loaded("LuckPerms", "5.5.71")
                + Answer.loaded("My_Plugin", "1.0\n\"b\"")
                + Answer.shared("ext", "My_Plugin", new TreeMap<>(Map.of(
                        "LuckPerms", new TreeSet<>(Set.of("registered-alias", "put")),
                        "My_Plugin", Set.of("declared"))))
                + Answer.unlike("My_Plugin makes land", List.of("My_Plugin", "Shop"))
                + Answer.unlike("somebody makes land", List.of(""))
                + Answer.off("Shop")
                + Answer.busy("Shop")
                + Answer.problem("[LuckPerms] no database")
                + Answer.OK
                + Answer.line(Answer.UNABLE, "this server takes no plugins")
                + Answer.line(Answer.REFUSED, "A needs B", "A")
                + Answer.line(Answer.FAILED, "an alias is gone", null)
                + Answer.line(Answer.FAILED, "A didn't\nenable", "A")
                + Answer.line(Answer.BROKEN, "no memory");
        check(said.equals(Files.readString(Path.of(args[1], "answers.txt"))), said);

        // With a server whose every call breaks off, nobody knows what that has changed.
        Class.forName("net.minecraft.server.MinecraftServer");
        for (int i = 0; i < 2; i++) {
            answer = ask(socket, "/srv/late-plugins\n");
            check(answer.equals("broken\tthe load agent: java.lang.StackOverflowError: again and again\n"), answer);
        }

        // A socket that can't be had doesn't stop a server from starting.
        Class.forName("dev.propel.load.LoadAgent")
                .getMethod("premain", String.class, Instrumentation.class)
                .invoke(null, "gone/load.sock", null);
        System.out.println("load check OK");
    }

    private static String ask(String socket, String request) throws Exception {
        try (SocketChannel s = SocketChannel.open(StandardProtocolFamily.UNIX)) {
            s.connect(UnixDomainSocketAddress.of(socket));
            s.write(ByteBuffer.wrap(request.getBytes(StandardCharsets.UTF_8)));
            s.shutdownOutput();
            return new String(Channels.newInputStream(s).readAllBytes(), StandardCharsets.UTF_8);
        } catch (java.io.IOException e) {
            return ""; // It hung up on what it didn't read to the end.
        }
    }

    private static void check(boolean ok, String what) {
        if (!ok) throw new AssertionError(what);
    }
}
