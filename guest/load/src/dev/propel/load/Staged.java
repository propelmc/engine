package dev.propel.load;

import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.StandardCopyOption;
import java.util.ArrayList;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.stream.Stream;
import org.bukkit.Bukkit;
import org.bukkit.permissions.Permission;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.PluginDescriptionFile;

/** A request's files, where guest init has put them: on the server's filesystem, but not in place yet. */
final class Staged {
    final List<PluginJar> jars = new ArrayList<>();
    private final List<Path> files = new ArrayList<>();
    private final Path from;
    private final Path to = Bukkit.getPluginsFolder().toPath();

    private Staged(Path from) {
        this.from = from;
    }

    /** What is in {@code from}, which is to become part of the server's {@code plugins}. */
    static Staged read(Path from) throws IOException, Refusal {
        Staged staged = new Staged(from);
        try (Stream<Path> all = Files.walk(from)) {
            for (Path file : all.filter(Files::isRegularFile).sorted().toList()) {
                boolean isJar = file.getParent().equals(from) && file.toString().endsWith(".jar");
                if (isJar) staged.jars.add(PluginJar.read(file));
                else staged.files.add(file);
            }
        }
        return staged;
    }

    /**
     * Refuses what the server would refuse, or log and go on without, as far as that can be told before
     * it has the plugins.
     */
    void check(Internals server) throws IOException, Refusal {
        if (jars.isEmpty()) throw new Refusal("no plugin is among the files");
        Set<String> names = new HashSet<>();
        for (PluginJar jar : jars) {
            String name = jar.yml.getName();
            Plugin loaded = plugin(server, name);
            if (loaded != null) {
                boolean same = loaded.getName().equalsIgnoreCase(name);
                String is = same ? " is loaded" : " is provided by " + loaded.getName();
                throw new Refusal(name, name + is + " already, and a running server can't replace it");
            }
            if (!names.add(key(name))) throw new Refusal(name, "two of the jars are " + name);
            if (Files.exists(to.resolve(jar.fileName()))) {
                throw new Refusal(name, "the server has a plugins/" + jar.fileName() + " already");
            }
            // Of two with one name the first stays. A start has the plugins' before the server's own.
            for (Permission p : jar.yml.getPermissions()) {
                if (server.bukkit.getPluginManager().getPermission(p.getName()) != null) {
                    throw new Refusal(name, name + " defines " + p.getName() + ", a permission the server has already");
                }
            }
        }
        for (Path file : files) {
            Path there = target(file);
            if (Files.isDirectory(there)) throw new Refusal("the server has a directory " + there);
            for (Path in = there.getParent(); !in.equals(to); in = in.getParent()) {
                if (Files.exists(in) && !Files.isDirectory(in)) {
                    throw new Refusal("the server has a file " + in + ", so there can be no " + there);
                }
            }
        }
        for (PluginJar jar : jars) jar.yml.getProvides().forEach(n -> names.add(key(n)));
        // Paper moves them from the first to the second at its first start since 26.4.
        refuseGenerators(names, Path.of("bukkit.yml"), "worlds");
        refuseGenerators(names, Path.of("config", "paper-global.yml"), "world-generators");
        for (PluginJar jar : jars) {
            for (String needed : jar.yml.getDepend()) {
                if (!names.contains(key(needed)) && plugin(server, needed) == null) {
                    String name = jar.yml.getName();
                    throw new Refusal(name, name + " needs " + needed + ", which isn't there");
                }
            }
        }
    }

    /** Refuses if {@code table} in {@code file} has one of {@code names} as a world's {@code generator} or {@code biome-provider}. */
    private static void refuseGenerators(Set<String> names, Path file, String table) throws IOException, Refusal {
        if (!Files.exists(file) || !(Yml.read(Files.newInputStream(file)).get(table) instanceof Map<?, ?> worlds)) return;
        for (Object world : worlds.values()) {
            if (!(world instanceof Map<?, ?> settings)) continue;
            for (String by : List.of("generator", "biome-provider")) {
                if (settings.get(by) == null) continue;
                // `Plugin:what of it`
                String generator = key(settings.get(by).toString().split(":")[0]);
                if (names.contains(generator)) {
                    throw new Refusal(file + " has " + generator + " make a world, and the worlds are there already");
                }
            }
        }
    }

    private static Plugin plugin(Internals server, String name) {
        return server.bukkit.getPluginManager().getPlugin(name);
    }

    /** As the server compares names. */
    static String key(String name) {
        return name.replace(' ', '_').toLowerCase(Locale.ENGLISH);
    }

    private Path target(Path file) {
        return to.resolve(from.relativize(file));
    }

    /** Moves the files into {@code plugins}, then the jars, which so have them from the start. */
    void putInPlace() throws IOException {
        for (Path file : files) {
            Path there = target(file);
            Files.createDirectories(there.getParent());
            Files.move(file, there, StandardCopyOption.REPLACE_EXISTING);
        }
        for (PluginJar jar : jars) jar.moveTo(to.resolve(jar.fileName()));
    }

    /** The plugins that Paper takes, in no particular order. */
    List<PluginDescriptionFile> expected() {
        return jars.stream().map(j -> j.yml).filter(yml -> !Internals.isBundled(yml)).toList();
    }
}
