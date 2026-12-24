package dev.propel.renew;

import java.io.IOException;
import java.net.StandardProtocolFamily;
import java.net.UnixDomainSocketAddress;
import java.nio.ByteBuffer;
import java.nio.channels.ServerSocketChannel;
import java.nio.channels.SocketChannel;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;

/**
 * Where guest init asks. A connection is one request, a line, and gets one line about it, {@code ok …} or
 * {@code err …}: {@code renew}, or {@code hold <player> <radius>} for the chunks around one.
 */
final class Listener implements Runnable {
    private final ServerSocketChannel socket;
    private final Renewer renewer;

    private Listener(ServerSocketChannel socket, Renewer renewer) {
        this.socket = socket;
        this.renewer = renewer;
    }

    static void start(String path, Renewer renewer) throws IOException {
        Path file = Path.of(path);
        Files.deleteIfExists(file);
        ServerSocketChannel socket = ServerSocketChannel.open(StandardProtocolFamily.UNIX);
        socket.bind(UnixDomainSocketAddress.of(file));
        Thread thread = new Thread(null, new Listener(socket, renewer), "propel-renew");
        thread.setDaemon(true);
        thread.start();
    }

    @Override
    public void run() {
        while (socket.isOpen()) {
            try (SocketChannel client = socket.accept()) {
                ByteBuffer line = StandardCharsets.UTF_8.encode(answer(client).replace('\n', ' ') + "\n");
                while (line.hasRemaining()) client.write(line);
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

    private String answer(SocketChannel client) {
        try {
            String[] request = line(client).split(" ");
            return switch (request[0]) {
                case "renew" -> renewer.renew();
                case "hold" -> renewer.hold(request[1], Integer.parseInt(request[2]));
                default -> "err no such request: " + request[0];
            };
        } catch (Throwable e) {
            return "err " + e;
        }
    }

    private static String line(SocketChannel client) throws IOException {
        ByteBuffer read = ByteBuffer.allocate(64);
        while (read.hasRemaining() && client.read(read) >= 0) {
            int end = read.position() - 1;
            if (end >= 0 && read.get(end) == '\n') return new String(read.array(), 0, end, StandardCharsets.UTF_8);
        }
        throw new IOException("not a request");
    }
}
