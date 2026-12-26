import java.io.BufferedInputStream;
import java.io.BufferedReader;
import java.io.ByteArrayOutputStream;
import java.io.DataInputStream;
import java.io.IOException;
import java.io.InputStreamReader;
import java.io.OutputStream;
import java.net.ServerSocket;
import java.net.Socket;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.time.LocalTime;
import java.util.Arrays;
import java.util.Properties;

/**
 * A server software that Propel doesn't know (IT-29): it listens on the game port and stops on `stop`, and has
 * words of its own for everything else. `realm.properties` in its directory says what it does otherwise:
 *
 * <ul>
 *   <li>`status=off`: it closes every connection unanswered, as Minecraft with `enable-status=false` does.
 * </ul>
 *
 * Its world is what `name NAME` calls it, which `who` tells. `save-all flush` writes it, until `lose the pen`.
 */
public final class Realm {
  private static final Properties OPTIONS = new Properties();
  private static final Path WORLD = Path.of("world/level.dat");

  public static void main(String[] args) throws Exception {
    Path options = Path.of("realm.properties");
    if (Files.exists(options)) {
      try (var in = Files.newInputStream(options)) {
        OPTIONS.load(in);
      }
    }
    log("Drawing the map");
    Thread.sleep(1000);
    var door = new ServerSocket(25565);
    Thread.ofPlatform().daemon().start(() -> {
      while (true) {
        try {
          Socket guest = door.accept();
          Thread.ofVirtual().start(() -> welcome(guest));
        } catch (IOException e) {
          return;
        }
      }
    });
    log("The realm is open");
    String name = Files.exists(WORLD) ? Files.readString(WORLD) : "nameless";
    boolean hasPen = true;
    var console = new BufferedReader(new InputStreamReader(System.in));
    for (String line; (line = console.readLine()) != null && !line.equals("stop"); ) {
      if (line.startsWith("name ")) {
        name = line.substring(5);
        log("So be it");
      } else if (line.equals("who")) {
        log("This is " + name);
      } else if (line.equals("lose the pen")) {
        hasPen = false;
        log("It is gone");
      } else if (line.equals("save-all flush") && hasPen) {
        // The new file takes the old one's place, as in Minecraft.
        Files.createDirectories(WORLD.getParent());
        Path draft = Files.writeString(WORLD.resolveSibling("draft"), name);
        Files.move(draft, WORLD, StandardCopyOption.REPLACE_EXISTING);
        log("It is written down");
      } else {
        log("Nobody here knows " + line);
      }
    }
    log("The realm is closed");
    System.exit(0);
  }

  private static boolean is(String option, String value) {
    return value.equals(OPTIONS.getProperty(option));
  }

  private static void log(String line) {
    System.out.println("[" + LocalTime.now().toString().substring(0, 8) + " INFO]: " + line);
  }

  /**
   * Answers a status ping: handshake, request, ping. Whoever logs in gets as much as a player does who comes in,
   * and stays until one of the two closes.
   */
  private static void welcome(Socket guest) {
    try (guest) {
      if (is("status", "off")) return;
      guest.setSoTimeout(10_000);
      var in = new DataInputStream(new BufferedInputStream(guest.getInputStream()));
      var out = guest.getOutputStream();
      byte[] handshake = packet(in);
      packet(in);
      if (handshake[handshake.length - 1] != 1) {
        out.write(new byte[32 << 10]);
        guest.setSoTimeout(0);
        in.readAllBytes();
        return;
      }
      byte[] status = "{\"version\":{\"name\":\"Realm 1\",\"protocol\":776},\"players\":{\"max\":20,\"online\":0}}"
          .getBytes(StandardCharsets.UTF_8);
      var body = new ByteArrayOutputStream();
      varint(body, status.length);
      body.write(status);
      send(out, 0, body.toByteArray());
      byte[] ping = packet(in);
      send(out, 1, Arrays.copyOfRange(ping, 1, ping.length));
    } catch (IOException e) {
      // Whoever it was has gone.
    }
  }

  private static byte[] packet(DataInputStream in) throws IOException {
    int length = 0;
    for (int shift = 0; ; shift += 7) {
      int b = in.readUnsignedByte();
      length |= (b & 0x7f) << shift;
      if (b < 0x80) return in.readNBytes(length);
    }
  }

  private static void varint(OutputStream out, int value) throws IOException {
    for (; value >= 0x80; value >>>= 7) {
      out.write(value & 0x7f | 0x80);
    }
    out.write(value);
  }

  private static void send(OutputStream out, int id, byte[] body) throws IOException {
    var frame = new ByteArrayOutputStream();
    varint(frame, body.length + 1);
    frame.write(id);
    frame.write(body);
    out.write(frame.toByteArray());
  }
}
