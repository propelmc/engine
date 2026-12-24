package dev.propel.load;

import java.io.IOException;
import java.lang.instrument.Instrumentation;
import java.lang.reflect.InvocationTargetException;
import java.net.StandardProtocolFamily;
import java.net.URL;
import java.net.URLClassLoader;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * Where guest init asks. A request is one line, the directory with the files; the answer is that of
 * {@link Loading#load}. One request at a time.
 */
final class Listener implements Runnable {
    private static final int MAX_REQUEST = 4096;

    private final ServerSocketChannel socket;
    private final Instrumentation inst;

    private Listener(ServerSocketChannel socket, Instrumentation inst) {
        this.socket = socket;
        this.inst = inst;
    }

    static void start(String path, Instrumentation inst) throws IOException {
        Path file = Path.of(path);
        Files.deleteIfExists(file);
        ServerSocketChannel socket = ServerSocketChannel.open(StandardProtocolFamily.UNIX);
        socket.bind(UnixDomainSocketAddress.of(file));
        Thread thread = new Thread(null, new Listener(socket, inst), "propel-load");
        thread.setDaemon(true);
        thread.start();
    }

    @Override
    public void run() {
        while (socket.isOpen()) {
            try (SocketChannel client = socket.accept()) {
                String staged = readLine(client);
                if (staged.isEmpty()) continue;
                ByteBuffer answer = StandardCharsets.UTF_8.encode(answer(staged));
                while (answer.hasRemaining()) client.write(answer);
            } catch (IOException e) {
                // The client has gone, or accept failed: don't spin if it keeps failing.
                try {
                    Thread.sleep(10);
                } catch (InterruptedException stop) {
                    return;
                }
            }
        }
    }

    private static String readLine(SocketChannel client) throws IOException {
        ByteBuffer line = ByteBuffer.allocate(MAX_REQUEST);
        while (line.hasRemaining() && client.read(line) >= 0) {
            int end = line.position() - 1;
            if (end >= 0 && line.get(end) == '\n') return new String(line.array(), 0, end, StandardCharsets.UTF_8);
        }
        return "";
    }

    /** {@link Loading}'s, which goes again with all its classes. */
    private String answer(String staged) {
        try {
            ClassLoader server = serverLoader();
            if (server == null) return "refused\tno Minecraft server has started in this JVM\n";
            URL jar = LoadAgent.class.getProtectionDomain().getCodeSource().getLocation();
            try (OneRequest own = new OneRequest(jar, server)) {
                Class<?> loading = Class.forName("dev.propel.load.Loading", true, own);
                return (String) loading.getMethod("load", Path.class).invoke(null, Path.of(staged));
            }
        } catch (Throwable e) {
            // Loading answers whatever goes wrong with the plugins. This is a fault of the agent's.
            Throwable cause = e instanceof InvocationTargetException ? e.getCause() : e;
            return "failed\tthe load agent: " + cause.toString().replaceAll("\\p{Cntrl}+", " ") + "\n";
        }
    }

    /**
     * The agent's classes for one request, next to the server's: this class's own loader need not know
     * those.
     */
    private static final class OneRequest extends URLClassLoader {
        OneRequest(URL agent, ClassLoader server) {
            super(new URL[] {agent}, server);
        }

        @Override
        protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            if (!name.startsWith("dev.propel.load.")) return super.loadClass(name, resolve);
            synchronized (getClassLoadingLock(name)) {
                Class<?> c = findLoadedClass(name);
                return c != null ? c : findClass(name);
            }
        }
    }

    private ClassLoader serverLoader() {
        for (Class<?> c : inst.getAllLoadedClasses()) {
            if (c.getName().equals("net.minecraft.server.MinecraftServer")) return c.getClassLoader();
        }
        return null;
    }
}
