import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.Channels;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.lang.instrument.Instrumentation;

/**
 * Checks the agent without a server: that it answers, that nothing keeps it from the next request, and
 * that until one it is a single thread. {@code cargo xtask load-agent} runs it after each build:
 * {@code java -javaagent:propel-load-agent.jar=SOCKET LoadCheck SOCKET}. What it does with plugins takes
 * a real server (tests/it).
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
        check(answer.equals("refused\tno Minecraft server has started in this JVM\n"), answer);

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
