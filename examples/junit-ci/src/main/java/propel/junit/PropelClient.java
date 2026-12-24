// SPDX-License-Identifier: Apache-2.0
package propel.junit;

import java.io.IOException;
import java.math.BigDecimal;
import java.net.URI;
import java.net.URLEncoder;
import java.net.http.HttpClient;
import java.net.http.HttpRequest;
import java.net.http.HttpResponse;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.time.Duration;
import java.util.ArrayList;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Map;

/**
 * A client of Propel's HTTP API v1 over the daemon's TCP listener ({@code http://127.0.0.1:7171},
 * {@code Authorization: Bearer <token>}): the JDK's {@link HttpClient}, no Unix-socket library.
 * Thread-safe; {@link #close()} releases its connections.
 */
public final class PropelClient implements AutoCloseable {
  /** Where {@code propel-engine serve} listens by default. */
  public static final URI DEFAULT_URL = URI.create("http://127.0.0.1:7171");
  /** The daemon's token file on Linux (mode 0640, group {@code propel}). */
  public static final Path TOKEN_FILE = Path.of("/var/lib/propel/api-token");

  private final URI base;
  private final String token;
  private final HttpClient http;

  public PropelClient(URI base, String token) {
    String b = base.toString();
    this.base = URI.create(b.endsWith("/") ? b.substring(0, b.length() - 1) : b);
    this.token = token;
    this.http = HttpClient.newBuilder()
        .version(HttpClient.Version.HTTP_1_1)
        .connectTimeout(Duration.ofSeconds(5))
        .build();
  }

  /**
   * The daemon from the environment: {@code PROPEL_URL} (default {@link #DEFAULT_URL}) and the
   * token in {@code PROPEL_API_TOKEN}, else in {@link #TOKEN_FILE}, else {@code
   * ~/.propel/api-token} (macOS).
   */
  public static PropelClient fromEnvironment() {
    String url = System.getenv("PROPEL_URL");
    return new PropelClient(url == null || url.isBlank() ? DEFAULT_URL : URI.create(url), token());
  }

  static String token() {
    String t = System.getenv("PROPEL_API_TOKEN");
    if (t != null && !t.isBlank()) {
      return t.trim();
    }
    List<Path> files = List.of(TOKEN_FILE, Path.of(System.getProperty("user.home"), ".propel", "api-token"));
    for (Path p : files) {
      try {
        return Files.readString(p).trim();
      } catch (IOException e) {
        // try the next one
      }
    }
    throw new PropelException(401, "unauthorized",
        "no API token: set PROPEL_API_TOKEN, or join the propel group to read " + TOKEN_FILE, false, null);
  }

  public URI url() {
    return base;
  }

  /** Closes the HTTP client (its connections and selector thread) once in-flight requests end. */
  @Override
  public void close() {
    http.close();
  }

  /** {@code GET /v1/health}. */
  public Map<String, Object> health() {
    return object(send("GET", "/v1/health", null, Duration.ofSeconds(10)));
  }

  /** {@code POST /v1/instances} for one instance of {@code snapshot}, waiting until it's ready. */
  public PropelInstance spawn(String snapshot, Duration timeout, Duration waitCapacity) {
    Map<String, Object> req = new LinkedHashMap<>();
    req.put("snapshot", snapshot);
    req.put("timeout_ms", timeout.toMillis());
    req.put("wait_capacity_ms", waitCapacity.toMillis());
    long t0 = System.nanoTime();
    Object v = send("POST", "/v1/instances", req, timeout.plus(waitCapacity).plusSeconds(30));
    Duration wall = Duration.ofNanos(System.nanoTime() - t0);
    return new PropelInstance(this, object(v), wall, t0);
  }

  /** {@code GET /v1/instances/{id}}. */
  public Map<String, Object> instance(String id) {
    return object(send("GET", "/v1/instances/" + path(id), null, Duration.ofSeconds(10)));
  }

  /** {@code GET /v1/instances} ({@code all}: with the recently exited ones). */
  public List<Map<String, Object>> instances(boolean all) {
    Object v = send("GET", "/v1/instances" + (all ? "?all=true" : ""), null, Duration.ofSeconds(10));
    List<Map<String, Object>> out = new ArrayList<>();
    for (Object o : (List<?>) v) {
      out.add(object(o));
    }
    return out;
  }

  /**
   * {@code POST /v1/instances/{id}/exec} with a console line: the lines it logged until {@code
   * expect} (a regex over ANSI-stripped lines) matched, or, without one, until {@code idle} passed
   * with nothing new (2 s, if longer, for the first line). An unmatched {@code expect} throws {@code expect_not_matched}.
   */
  public ExecResult exec(String id, String line, String expect, Duration idle, Duration timeout) {
    Map<String, Object> req = new LinkedHashMap<>();
    req.put("line", line);
    if (expect != null) {
      req.put("expect", expect);
    }
    if (idle != null) {
      req.put("idle_ms", idle.toMillis());
    }
    req.put("timeout_ms", timeout.toMillis());
    Map<String, Object> r = object(send("POST", "/v1/instances/" + path(id) + "/exec", req, timeout.plusSeconds(10)));
    List<String> lines = new ArrayList<>();
    for (Object o : (List<?>) r.get("lines")) {
      lines.add((String) o);
    }
    return new ExecResult(Boolean.TRUE.equals(r.get("matched")), List.copyOf(lines),
        number(r, "offset_from").longValue(), number(r, "offset_to").longValue());
  }

  /** {@code POST /v1/instances/{id}/exec} with {@code shell: true}: a command in the guest. */
  public ShellResult shell(String id, Duration timeout, String... argv) {
    Map<String, Object> req = new LinkedHashMap<>();
    req.put("shell", true);
    req.put("argv", List.of(argv));
    req.put("timeout_ms", timeout.toMillis());
    Map<String, Object> r = object(send("POST", "/v1/instances/" + path(id) + "/exec", req, timeout.plusSeconds(10)));
    return new ShellResult(number(r, "status").intValue(), (String) r.get("stdout"), (String) r.get("stderr"));
  }

  /** {@code DELETE /v1/instances/{id}?ignore_missing=true}: stops it and releases everything. */
  public void kill(String id) {
    send("DELETE", "/v1/instances/" + path(id) + "?ignore_missing=true", null, Duration.ofSeconds(60));
  }

  /** A console {@code exec}'s answer. */
  public record ExecResult(boolean matched, List<String> lines, long offsetFrom, long offsetTo) {
    /** Whether any line contains {@code text}. */
    public boolean contains(String text) {
      return lines.stream().anyMatch(l -> l.contains(text));
    }
  }

  /** A shell {@code exec}'s answer. */
  public record ShellResult(int status, String stdout, String stderr) {}

  /** Sends one request; a non-2xx answer throws its {@link PropelException}. */
  Object send(String method, String path, Object body, Duration timeout) {
    HttpRequest.Builder b = HttpRequest.newBuilder(URI.create(base + path))
        .timeout(timeout)
        .header("Accept", "application/json")
        .header("Authorization", "Bearer " + token);
    if (body == null) {
      b.method(method, HttpRequest.BodyPublishers.noBody());
    } else {
      b.header("Content-Type", "application/json")
          .method(method, HttpRequest.BodyPublishers.ofString(Json.write(body)));
    }
    HttpResponse<String> r;
    try {
      r = http.send(b.build(), HttpResponse.BodyHandlers.ofString(StandardCharsets.UTF_8));
    } catch (IOException e) {
      throw new PropelException("daemon_unreachable", method + " " + base + path + ": " + e, e);
    } catch (InterruptedException e) {
      Thread.currentThread().interrupt();
      throw new PropelException("daemon_unreachable", method + " " + base + path + ": interrupted", e);
    }
    int status = r.statusCode();
    if (status / 100 == 2) {
      return r.body().isBlank() ? Map.of() : Json.parse(r.body());
    }
    throw error(status, r.body());
  }

  static PropelException error(int status, String body) {
    try {
      Map<String, Object> e = object(Json.object(body).get("error"));
      Object details = e.get("details");
      return new PropelException(status, String.valueOf(e.get("code")), String.valueOf(e.get("message")),
          Boolean.TRUE.equals(e.get("retryable")), details instanceof Map<?, ?> ? object(details) : null);
    } catch (RuntimeException notAnErrorBody) {
      return new PropelException(status, "internal", "HTTP " + status + ": " + Json.abbreviate(body), false, null);
    }
  }

  @SuppressWarnings("unchecked")
  static Map<String, Object> object(Object v) {
    if (v instanceof Map<?, ?> m) {
      return (Map<String, Object>) m;
    }
    throw new IllegalArgumentException("expected a JSON object, got " + v);
  }

  static BigDecimal number(Map<String, Object> m, String key) {
    if (m.get(key) instanceof BigDecimal d) {
      return d;
    }
    throw new IllegalArgumentException("expected a number at " + key + " in " + m);
  }

  private static String path(String id) {
    return URLEncoder.encode(id, StandardCharsets.UTF_8);
  }
}
