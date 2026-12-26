package dev.propel.probe;

import org.bukkit.Bukkit;
import org.bukkit.Location;
import org.bukkit.World;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.entity.EntityType;
import org.bukkit.plugin.java.JavaPlugin;

import java.io.*;
import java.lang.management.ManagementFactory;
import java.net.*;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.security.KeyStore;
import java.security.SecureRandom;
import java.security.cert.CertificateFactory;
import java.security.cert.X509Certificate;
import java.sql.*;
import java.util.*;
import java.util.concurrent.*;
import java.util.concurrent.atomic.*;

/** Ordinary Paper plugin. Deliberately has ZERO snapshot/checkpoint awareness. */
public final class ProbePlugin extends JavaPlugin {
    private final AtomicLong mem = new AtomicLong();
    private final AtomicLong sched = new AtomicLong(), timer = new AtomicLong();
    private final AtomicLong dbTimerWrites = new AtomicLong(), dbErrors = new AtomicLong();
    private final AtomicLong accepts = new AtomicLong(), binds = new AtomicLong(), watchEvents = new AtomicLong();
    private final long[] schedTs = new long[64], timerTs = new long[64];
    private final AtomicInteger schedIdx = new AtomicInteger(), timerIdx = new AtomicInteger();
    private volatile String lastDbError = "", lastWatch = "";
    private volatile long enableNanos, enableWall;
    private Connection db;
    private final Object dbLock = new Object();
    private ScheduledExecutorService ses;
    private java.util.Timer jtimer;
    private ServerSocket server;
    private int serverIdentity;
    private WatchService watcher;
    // bench state
    private volatile long benchStartNanos, benchEndNanos; private final AtomicInteger benchChunks = new AtomicInteger();
    private volatile int benchTarget;
    // RNG state created before the snapshot: clones share it unless the guest renews it.
    private SecureRandom nativePrng, drbg;
    private final Random plain = new Random();
    // Given a seed: clones must go on sharing it.
    private final Random seeded = new Random(42);

    @Override public void onEnable() {
        enableNanos = System.nanoTime(); enableWall = System.currentTimeMillis();
        try {
            getDataFolder().mkdirs();
            Class.forName("org.sqlite.JDBC");
            db = DriverManager.getConnection("jdbc:sqlite:" + new File(getDataFolder(), "probe.db").getAbsolutePath());
            try (Statement s = db.createStatement()) {
                s.executeUpdate("CREATE TABLE IF NOT EXISTS kv(k TEXT PRIMARY KEY, v INTEGER NOT NULL)");
                s.executeUpdate("INSERT OR IGNORE INTO kv VALUES('bump',0),('timer',0)");
            }
        } catch (Exception e) { throw new RuntimeException(e); }

        // periodic SQLite write timer (Bukkit async, every 2 s) - touches only k='timer'
        Bukkit.getScheduler().runTaskTimerAsynchronously(this, () -> {
            synchronized (dbLock) {
                try (Statement s = db.createStatement()) { s.executeUpdate("UPDATE kv SET v=v+1 WHERE k='timer'"); dbTimerWrites.incrementAndGet(); }
                catch (SQLException e) { dbErrors.incrementAndGet(); lastDbError = "timer: " + e.getMessage(); }
            }
        }, 40L, 40L);

        ses = Executors.newSingleThreadScheduledExecutor(r -> { Thread t = new Thread(r, "probe-ses"); t.setDaemon(true); return t; });
        ses.scheduleAtFixedRate(() -> { sched.incrementAndGet(); schedTs[schedIdx.getAndIncrement() & 63] = System.nanoTime(); }, 500, 500, TimeUnit.MILLISECONDS);
        jtimer = new java.util.Timer("probe-jutimer", true);
        jtimer.scheduleAtFixedRate(new TimerTask() { public void run() { timer.incrementAndGet(); timerTs[timerIdx.getAndIncrement() & 63] = System.nanoTime(); } }, 500, 500);

        try {
            server = new ServerSocket();
            server.setReuseAddress(true);
            server.bind(new InetSocketAddress(8123), 64);
            binds.incrementAndGet();
            serverIdentity = System.identityHashCode(server);
        } catch (IOException e) { throw new RuntimeException(e); }
        Thread acc = new Thread(this::acceptLoop, "probe-http-acceptor"); acc.setDaemon(true); acc.start();

        // An ordinary plugin-owned WatchService on LuckPerms' data dir (independent of LuckPerms' own watcher)
        try {
            Path lp = getDataFolder().toPath().getParent().resolve("LuckPerms");
            watcher = FileSystems.getDefault().newWatchService();
            lp.register(watcher, StandardWatchEventKinds.ENTRY_CREATE, StandardWatchEventKinds.ENTRY_MODIFY, StandardWatchEventKinds.ENTRY_DELETE);
            Thread w = new Thread(() -> {
                try { while (true) { WatchKey k = watcher.take(); for (WatchEvent<?> ev : k.pollEvents()) { watchEvents.incrementAndGet(); lastWatch = ev.kind().name() + ":" + ev.context(); } k.reset(); } }
                catch (Exception ignored) {}
            }, "probe-watch"); w.setDaemon(true); w.start();
        } catch (IOException e) { getLogger().warning("watch failed: " + e); }
        try {
            nativePrng = SecureRandom.getInstance("NativePRNG"); nativePrng.nextBytes(new byte[16]);
            drbg = SecureRandom.getInstance("DRBG"); drbg.nextBytes(new byte[16]);
            UUID.randomUUID(); // initialises UUID's own SecureRandom before the snapshot
            Math.random(); // and Math's own Random
            ses.submit(() -> ThreadLocalRandom.current().nextLong()).get(); // and this thread's seed
        } catch (Exception e) { getLogger().warning("[PROBE] rng: " + e); }
        getLogger().info("[PROBE] enabled; http :8123 bound, sqlite open, timers armed");
    }

    @Override public void onDisable() {
        try { server.close(); } catch (Exception ignored) {}
        ses.shutdownNow(); jtimer.cancel();
        try { db.close(); } catch (Exception ignored) {}
    }

    private void acceptLoop() {
        while (true) {
            Socket c;
            try { c = server.accept(); } catch (IOException e) { getLogger().severe("[PROBE] accept failed: " + e); try { Thread.sleep(200); } catch (InterruptedException ie) { return; } continue; }
            accepts.incrementAndGet();
            Thread t = new Thread(() -> handle(c), "probe-http-conn"); t.setDaemon(true); t.start();
        }
    }

    private void handle(Socket c) {
        try (c) {
            c.setSoTimeout(5000);
            BufferedReader in = new BufferedReader(new InputStreamReader(c.getInputStream(), StandardCharsets.ISO_8859_1));
            String line = in.readLine(); if (line == null) return;
            String target = line.split(" ")[1];
            while (true) { String h = in.readLine(); if (h == null || h.isEmpty()) break; }
            String path = target, query = "";
            int q = target.indexOf('?'); if (q >= 0) { path = target.substring(0, q); query = target.substring(q + 1); }
            Map<String, String> params = new HashMap<>();
            for (String kv : query.split("&")) { int e = kv.indexOf('='); if (e > 0) params.put(kv.substring(0, e), kv.substring(e + 1)); }
            String body; int code = 200;
            switch (path) {
                case "/state" -> body = state();
                case "/bump" -> body = bump();
                case "/spark" -> body = spark();
                case "/mspt" -> body = mspt();
                case "/bench" -> body = bench(params);
                case "/benchstatus" -> body = benchStatus();
                case "/clock" -> body = String.format(Locale.ROOT, "{\"wallMs\":%d,\"nanos\":%d}", System.currentTimeMillis(), System.nanoTime());
                case "/noflush" -> body = noFlush();
                case "/rng" -> body = rng();
                case "/fonts" -> body = fonts();
                case "/dns" -> body = dns(params.getOrDefault("host", ""));
                case "/tls" -> body = tls(params.getOrDefault("host", ""), Integer.parseInt(params.getOrDefault("port", "443")));
                default -> { code = 404; body = "{\"error\":\"not found\"}"; }
            }
            byte[] b = body.getBytes(StandardCharsets.UTF_8);
            OutputStream o = c.getOutputStream();
            o.write(("HTTP/1.1 " + code + (code == 200 ? " OK" : " Not Found") + "\r\nContent-Type: application/json\r\nContent-Length: " + b.length + "\r\nConnection: close\r\n\r\n").getBytes(StandardCharsets.ISO_8859_1));
            o.write(b); o.flush();
        } catch (Exception e) { getLogger().warning("[PROBE] http handler: " + e); }
    }

    private long readKv(String k) throws SQLException {
        try (PreparedStatement p = db.prepareStatement("SELECT v FROM kv WHERE k=?")) { p.setString(1, k); try (ResultSet r = p.executeQuery()) { return r.next() ? r.getLong(1) : -1; } }
    }

    private static double minThreeMs(long[] ts, int idx) {
        // the least time that three executions in a row took among the last 16 (catch-up storms show ~0 ms)
        double min = Double.MAX_VALUE; int n = Math.min(idx, 16);
        for (int i = 2; i < n; i++) { long a = ts[(idx - i - 1) & 63], b = ts[(idx - i + 1) & 63]; min = Math.min(min, (b - a) / 1e6); }
        return n < 3 ? -1 : min;
    }

    private String state() {
        long dbBump, dbTimer; String err = "";
        synchronized (dbLock) {
            try { dbBump = readKv("bump"); dbTimer = readKv("timer"); } catch (SQLException e) { dbBump = dbTimer = -2; err = e.getMessage(); dbErrors.incrementAndGet(); lastDbError = "read: " + err; }
        }
        return String.format(Locale.ROOT,
            "{\"mem\":%d,\"dbBump\":%d,\"dbTimer\":%d,\"dbTimerWrites\":%d,\"dbErrors\":%d,\"lastDbError\":%s,\"sched\":%d,\"timer\":%d," +
            "\"schedMinThreeMs\":%.1f,\"timerMinThreeMs\":%.1f,\"accepts\":%d,\"binds\":%d,\"listenerId\":%d,\"listenerClosed\":%b," +
            "\"watchEvents\":%d,\"lastWatch\":%s,\"nanosSinceEnableMs\":%d,\"wallSinceEnableMs\":%d,\"jvmUptimeMs\":%d}",
            mem.get(), dbBump, dbTimer, dbTimerWrites.get(), dbErrors.get(), js(lastDbError), sched.get(), timer.get(),
            minThreeMs(schedTs, schedIdx.get()), minThreeMs(timerTs, timerIdx.get()), accepts.get(), binds.get(), serverIdentity, server.isClosed(),
            watchEvents.get(), js(lastWatch), (System.nanoTime() - enableNanos) / 1_000_000, System.currentTimeMillis() - enableWall,
            ManagementFactory.getRuntimeMXBean().getUptime());
    }

    /** Immediate in-memory mutation + SQLite UPDATE + SELECT on the pre-snapshot connection. No reconnect logic. */
    private String bump() {
        long m = mem.incrementAndGet(); long v = -1; String err = ""; boolean ok = true;
        long t0 = System.nanoTime();
        synchronized (dbLock) {
            try (Statement s = db.createStatement()) { s.executeUpdate("UPDATE kv SET v=v+1 WHERE k='bump'"); v = readKv("bump"); }
            catch (SQLException e) { ok = false; err = e.getMessage(); dbErrors.incrementAndGet(); lastDbError = "bump: " + err; }
        }
        return String.format(Locale.ROOT, "{\"ok\":%b,\"mem\":%d,\"dbBump\":%d,\"err\":%s,\"sqlUs\":%d}", ok, m, v, js(err), (System.nanoTime() - t0) / 1000);
    }

    private String spark() {
        StringBuilder sb = new StringBuilder("{");
        List<String> threads = new ArrayList<>();
        for (Thread t : Thread.getAllStackTraces().keySet()) if (t.getName().toLowerCase(Locale.ROOT).contains("spark")) threads.add(t.getName() + "/" + t.getState());
        Collections.sort(threads);
        sb.append("\"sparkThreads\":").append(js(String.join(",", threads)));
        try {
            Object spark = null;
            for (Class<?> c : Bukkit.getServicesManager().getKnownServices()) if (c.getName().equals("me.lucko.spark.api.Spark")) spark = Bukkit.getServicesManager().getRegistration(c).getProvider();
            if (spark == null) { Class<?> p = Class.forName("me.lucko.spark.api.SparkProvider", true, Bukkit.getServer().getClass().getClassLoader()); spark = p.getMethod("get").invoke(null); }
            Object tps = spark.getClass().getMethod("tps").invoke(spark);
            Object mspt = spark.getClass().getMethod("mspt").invoke(spark);
            Object tpsAll = find(tps.getClass(), "poll").invoke(tps);
            Object msAll = find(mspt.getClass(), "poll").invoke(mspt);
            sb.append(",\"api\":true,\"tps\":").append(js(Arrays.toString((double[]) tpsAll)));
            Object[] ms = (Object[]) msAll; StringBuilder m = new StringBuilder();
            for (Object a : ms) { m.append(String.format(Locale.ROOT, "[mean=%.2f,median=%.2f,p95=%.2f,max=%.2f]", call(a, "mean"), call(a, "median"), call(a, "percentile95th"), call(a, "max"))); }
            sb.append(",\"msptWindows\":").append(js(m.toString()));
        } catch (Throwable t) { sb.append(",\"api\":false,\"apiErr\":").append(js(t.toString())); }
        return sb.append("}").toString();
    }
    private static double call(Object o, String m) throws Exception { return ((Number) find(o.getClass(), m).invoke(o)).doubleValue(); }
    /** zero-arg method lookup via public interfaces (spark's impls are anonymous/non-public classes) */
    private static java.lang.reflect.Method find(Class<?> c, String name) throws NoSuchMethodException {
        Deque<Class<?>> q = new ArrayDeque<>(); q.add(c);
        while (!q.isEmpty()) { Class<?> k = q.poll();
            if (java.lang.reflect.Modifier.isPublic(k.getModifiers())) for (var m : k.getDeclaredMethods()) if (m.getName().equals(name) && m.getParameterCount() == 0 && java.lang.reflect.Modifier.isPublic(m.getModifiers())) return m;
            q.addAll(Arrays.asList(k.getInterfaces())); if (k.getSuperclass() != null) q.add(k.getSuperclass()); }
        throw new NoSuchMethodException(c + "." + name);
    }

    private String mspt() {
        long[] t = Bukkit.getServer().getTickTimes();
        double[] ms = new double[t.length]; for (int i = 0; i < t.length; i++) ms[i] = t[i] / 1e6;
        double[] s = ms.clone(); Arrays.sort(s); double sum = 0; for (double d : s) sum += d;
        return String.format(Locale.ROOT, "{\"n\":%d,\"avg\":%.3f,\"median\":%.3f,\"p95\":%.3f,\"max\":%.3f,\"tps\":%s,\"raw\":%s}",
            s.length, sum / s.length, s[s.length / 2], s[(int) (s.length * 0.95)], s[s.length - 1], Arrays.toString(Bukkit.getServer().getTPS()), Arrays.toString(ms));
    }

    /**
     * Fixed deterministic load: spawn N cows in the middle of the area that IT-7 force-loads (chunks 0 to 2), where
     * all of them stay and tick whatever else is loaded, + async-generate M new chunks far away.
     */
    private String bench(Map<String, String> p) {
        int mobs = Integer.parseInt(p.getOrDefault("mobs", "300")), chunks = Integer.parseInt(p.getOrDefault("chunks", "100"));
        int base = Integer.parseInt(p.getOrDefault("base", "200"));
        benchTarget = chunks; benchChunks.set(0); benchEndNanos = 0; benchStartNanos = System.nanoTime();
        Bukkit.getScheduler().runTask(this, () -> {
            World w = Bukkit.getWorlds().get(0); Location at = w.getHighestBlockAt(24, 24).getLocation();
            for (int i = 0; i < mobs; i++) w.spawnEntity(at.clone().add((i % 20) - 10, 1, (i / 20) - 10), EntityType.COW);
            int side = (int) Math.ceil(Math.sqrt(chunks)); int n = 0;
            for (int x = 0; x < side && n < chunks; x++) for (int z = 0; z < side && n < chunks; z++, n++) {
                w.getChunkAtAsync(base + x, base + z, true).thenAccept(ch -> { if (benchChunks.incrementAndGet() == benchTarget) benchEndNanos = System.nanoTime(); });
            }
        });
        return "{\"started\":true,\"mobs\":" + mobs + ",\"chunks\":" + chunks + "}";
    }
    /** Takes Propel's flush command away, as on a server whose flush plugin failed to load. */
    private String noFlush() throws Exception {
        return Bukkit.getScheduler().callSyncMethod(this, () -> {
            Map<String, Command> known = Bukkit.getCommandMap().getKnownCommands();
            return "{\"gone\":" + (known.remove("propel:flush") != null) + "}";
        }).get(10, TimeUnit.SECONDS);
    }
    private String benchStatus() {
        long end = benchEndNanos;
        return String.format(Locale.ROOT, "{\"done\":%d,\"target\":%d,\"elapsedMs\":%.1f,\"finished\":%b,\"entities\":%d}", benchChunks.get(), benchTarget,
            ((end == 0 ? System.nanoTime() : end) - benchStartNanos) / 1e6, end != 0, Bukkit.getWorlds().get(0).getEntityCount());
    }

    /** `probe dns <host>…`: resolves each now (a warmup line, so the lookups predate the snapshot). */
    @Override public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        if (args.length >= 1 && args[0].equals("dns")) {
            for (int i = 1; i < args.length; i++) getLogger().info("[PROBE] dns " + args[i] + " -> " + dns(args[i]));
            getLogger().info("[PROBE] dns done");
            return true;
        }
        return false;
    }

    private static String hex(byte[] b) { StringBuilder sb = new StringBuilder(); for (byte x : b) sb.append(String.format("%02x", x)); return sb.toString(); }

    private String rng() {
        byte[] u = new byte[16], n = new byte[16], d = new byte[16];
        try (InputStream in = new FileInputStream("/dev/urandom")) { in.readNBytes(u, 0, 16); } catch (IOException e) { return "{\"err\":" + js(e.toString()) + "}"; }
        nativePrng.nextBytes(n); drbg.nextBytes(d);
        long worker; UUID entity;
        try {
            worker = ses.submit(() -> ThreadLocalRandom.current().nextLong()).get(5, TimeUnit.SECONDS);
            entity = Bukkit.getScheduler().callSyncMethod(this, () -> { World w = Bukkit.getWorlds().get(0); return w.createEntity(w.getSpawnLocation(), org.bukkit.entity.Marker.class).getUniqueId(); }).get(5, TimeUnit.SECONDS);
        } catch (Exception e) { return "{\"err\":" + js(e.toString()) + "}"; }
        return String.format(Locale.ROOT, "{\"urandom\":\"%s\",\"nativePrng\":\"%s\",\"drbg\":\"%s\",\"uuid\":\"%s\",\"plain\":\"%x\",\"math\":\"%a\",\"worker\":\"%x\",\"entity\":\"%s\",\"seeded\":\"%x\"}",
            hex(u), hex(n), hex(d), UUID.randomUUID(), plain.nextLong(), Math.random(), worker, entity, seeded.nextLong());
    }

    /** How many pixels a text has in a TTF the plugin loads itself, a logical font and a name the guest doesn't have. */
    private String fonts() {
        try {
            java.awt.Font own = java.awt.Font.createFont(java.awt.Font.TRUETYPE_FONT, new File("/usr/share/fonts/truetype/dejavu/DejaVuSerif.ttf"));
            return String.format(Locale.ROOT, "{\"own\":%d,\"sans\":%d,\"mono\":%d,\"arial\":%d,\"err\":\"\"}", inked(own.deriveFont(24f)),
                inked(new java.awt.Font(java.awt.Font.SANS_SERIF, java.awt.Font.BOLD, 24)),
                inked(new java.awt.Font(java.awt.Font.MONOSPACED, java.awt.Font.PLAIN, 24)), inked(new java.awt.Font("Arial", java.awt.Font.PLAIN, 24)));
        } catch (Exception | Error e) { return "{\"err\":" + js(e.toString()) + "}"; } // no physical font is an Error
    }

    private static int inked(java.awt.Font f) {
        var image = new java.awt.image.BufferedImage(200, 40, java.awt.image.BufferedImage.TYPE_INT_ARGB);
        var g = image.createGraphics(); g.setFont(f); g.drawString("Propel", 2, 30); g.dispose();
        int n = 0;
        for (int p : image.getRGB(0, 0, 200, 40, null, 0, 200)) if (p >>> 24 != 0) n++;
        return n;
    }

    /** A lookup through the JVM's resolver (and its caches: positive TTL 0, negative per java.security). */
    private String dns(String host) {
        long t0 = System.nanoTime();
        try {
            List<String> a = new ArrayList<>();
            for (InetAddress i : InetAddress.getAllByName(host)) a.add(js(i.getHostAddress()));
            return String.format(Locale.ROOT, "{\"host\":%s,\"addrs\":[%s],\"err\":\"\",\"ms\":%.1f}", js(host), String.join(",", a), (System.nanoTime() - t0) / 1e6);
        } catch (Exception e) {
            return String.format(Locale.ROOT, "{\"host\":%s,\"addrs\":[],\"err\":%s,\"ms\":%.1f}", js(host), js(e.toString()), (System.nanoTime() - t0) / 1e6);
        }
    }

    /** A TLS handshake with hostname verification against the CA in this plugin's data folder (`ca.pem`). */
    private String tls(String host, int port) {
        try {
            KeyStore ks = KeyStore.getInstance(KeyStore.getDefaultType()); ks.load(null, null);
            try (InputStream in = new FileInputStream(new File(getDataFolder(), "ca.pem"))) {
                ks.setCertificateEntry("it-ca", CertificateFactory.getInstance("X.509").generateCertificate(in));
            }
            javax.net.ssl.TrustManagerFactory tmf = javax.net.ssl.TrustManagerFactory.getInstance(javax.net.ssl.TrustManagerFactory.getDefaultAlgorithm());
            tmf.init(ks);
            javax.net.ssl.SSLContext ctx = javax.net.ssl.SSLContext.getInstance("TLS");
            ctx.init(null, tmf.getTrustManagers(), null);
            try (Socket raw = new Socket()) {
                raw.connect(new InetSocketAddress(host, port), 3000);
                raw.setSoTimeout(3000);
                try (javax.net.ssl.SSLSocket s = (javax.net.ssl.SSLSocket) ctx.getSocketFactory().createSocket(raw, host, port, false)) {
                    javax.net.ssl.SSLParameters p = s.getSSLParameters();
                    p.setEndpointIdentificationAlgorithm("HTTPS");
                    s.setSSLParameters(p);
                    s.startHandshake();
                    X509Certificate leaf = (X509Certificate) s.getSession().getPeerCertificates()[0];
                    return String.format(Locale.ROOT, "{\"ok\":true,\"ip\":%s,\"subject\":%s,\"notAfter\":%s,\"now\":%d}",
                        js(raw.getInetAddress().getHostAddress()), js(leaf.getSubjectX500Principal().getName()), js(leaf.getNotAfter().toInstant().toString()), System.currentTimeMillis());
                }
            }
        } catch (Exception e) {
            Throwable root = e; while (root.getCause() != null) root = root.getCause();
            return String.format(Locale.ROOT, "{\"ok\":false,\"err\":%s,\"cause\":%s,\"now\":%d}", js(e.toString()), js(root.toString()), System.currentTimeMillis());
        }
    }

    private static String js(String s) { return "\"" + s.replace("\\", "\\\\").replace("\"", "\\\"").replace("\n", " ") + "\""; }
}
