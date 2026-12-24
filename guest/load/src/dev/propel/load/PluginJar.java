package dev.propel.load;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.file.DirectoryStream;
import java.nio.file.FileSystem;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.jar.Attributes;
import java.util.jar.JarFile;
import java.util.jar.Manifest;
import java.util.zip.ZipEntry;
import org.bukkit.plugin.InvalidDescriptionException;
import org.bukkit.plugin.PluginDescriptionFile;
import org.yaml.snakeyaml.LoaderOptions;
import org.yaml.snakeyaml.Yaml;
import org.yaml.snakeyaml.constructor.SafeConstructor;
import org.yaml.snakeyaml.error.YAMLException;

/** One plugin's jar and what it says of itself. */
final class PluginJar {
    private static final String PAPER = "paper-plugin.yml";
    private static final String BUKKIT = "plugin.yml";
    private static final String NAMES = "paperweight-mappings-namespace";

    final PluginDescriptionFile yml;
    private Path file;

    private PluginJar(Path file, PluginDescriptionFile yml) {
        this.file = file;
        this.yml = yml;
    }

    String fileName() {
        return file.getFileName().toString();
    }

    void moveTo(Path there) throws IOException {
        file = Files.move(file, there);
    }

    Path file() {
        return file;
    }

    /**
     * Reads the jar {@code file}. One that is Paper's as well as Bukkit's loses the Paper half: a server
     * that runs loads no Paper plugin.
     */
    static PluginJar read(Path file) throws Refusal {
        String name = file.getFileName().toString();
        boolean isPaper;
        PluginDescriptionFile yml;
        // Unverified: with a broken signature Paper has the last word.
        try (JarFile jar = new JarFile(file.toFile(), false)) {
            isPaper = jar.getEntry(PAPER) != null;
            if (isPaper) checkTheyAreTheSame(name, yaml(jar, PAPER), yaml(jar, BUKKIT));
            ZipEntry entry = jar.getEntry(BUKKIT);
            if (entry == null) throw new Refusal(name + " has no plugin.yml");
            try (InputStream in = jar.getInputStream(entry)) {
                yml = new PluginDescriptionFile(in);
            }
        } catch (IOException | InvalidDescriptionException | YAMLException e) {
            throw new Refusal(name + " can't be read as a plugin: " + e.getMessage());
        }
        if (isPaper) {
            try {
                dropPaperHalf(file);
            } catch (IOException e) {
                throw new Refusal(name + " can't be made a Bukkit plugin: " + e);
            }
        }
        return new PluginJar(file, yml);
    }

    /**
     * Refuses a Paper plugin whose {@code plugin.yml} isn't there or would be another plugin, less of it,
     * or one that starts at another time.
     */
    private static void checkTheyAreTheSame(String jar, Map<?, ?> paper, Map<?, ?> bukkit) throws Refusal {
        for (String key : List.of("bootstrapper", "loader")) {
            if (paper.get(key) != null) {
                throw new Refusal(jar + " has a " + key + ", which runs only while a server starts");
            }
        }
        if (bukkit == null) {
            throw new Refusal(jar + " has only a paper-plugin.yml, which only a starting server loads");
        }
        String differs = null;
        for (String key : List.of("name", "main")) {
            if (!Objects.equals(paper.get(key), bukkit.get(key))) differs = key;
        }
        if (!load(paper).equals(load(bukkit))) differs = "load";
        // Without it Bukkit takes the plugin for one from before 1.13, and changes its code.
        if (bukkit.get("api-version") == null) differs = "api-version";
        // What Bukkit would download, and Paper doesn't.
        for (String key : List.of("libraries", "paper-plugin-loader")) {
            if (bukkit.get(key) != null) differs = key;
        }
        if (!names(bukkit, "depend", "softdepend", "loadbefore").containsAll(dependencies(paper))) {
            differs = "dependencies";
        }
        if (differs != null) {
            throw new Refusal(jar + " is a Paper plugin, and its plugin.yml isn't the same one (" + differs + ")");
        }
    }

    private static String load(Map<?, ?> yml) {
        Object load = yml.get("load");
        return load == null ? "POSTWORLD" : load.toString().toUpperCase(Locale.ROOT);
    }

    /** Whom a {@code paper-plugin.yml} names. */
    private static List<String> dependencies(Map<?, ?> paper) {
        return paper.get("dependencies") instanceof Map<?, ?> all && all.get("server") instanceof Map<?, ?> named
                ? named.keySet().stream().map(PluginJar::name).toList()
                : List.of();
    }

    private static List<String> names(Map<?, ?> yml, String... keys) {
        return List.of(keys).stream()
                .flatMap(key -> yml.get(key) instanceof List<?> list ? list.stream() : null)
                .map(PluginJar::name)
                .toList();
    }

    private static String name(Object text) {
        return String.valueOf(text).replace(' ', '_').toLowerCase(Locale.ENGLISH);
    }

    private static Map<?, ?> yaml(JarFile jar, String entry) throws IOException {
        ZipEntry found = jar.getEntry(entry);
        if (found == null) return null;
        try (InputStream in = jar.getInputStream(found)) {
            Object yml = new Yaml(new SafeConstructor(new LoaderOptions())).load(in);
            if (yml instanceof Map<?, ?> map) return map;
            throw new IOException(entry + " is no table");
        }
    }

    private static void dropPaperHalf(Path file) throws IOException {
        try (FileSystem jar = FileSystems.newFileSystem(file)) {
            Files.delete(jar.getPath(PAPER));
            Path metaInf = jar.getPath("META-INF");
            Path path = metaInf.resolve("MANIFEST.MF");
            Manifest manifest = new Manifest();
            if (Files.exists(path)) {
                try (InputStream in = Files.newInputStream(path)) {
                    manifest.read(in);
                }
            }
            // A Paper plugin has Mojang's names without saying so. Of one that is Bukkit's Paper would
            // think that it has Spigot's, and translate them.
            Attributes main = manifest.getMainAttributes();
            if (main.getValue(NAMES) != null) return;
            main.putIfAbsent(Attributes.Name.MANIFEST_VERSION, "1.0");
            main.putValue(NAMES, "mojang");
            Files.createDirectories(metaInf);
            try (OutputStream out = Files.newOutputStream(path)) {
                manifest.write(out);
            }
            // A signature of the manifest isn't right any more.
            try (DirectoryStream<Path> signatures = Files.newDirectoryStream(metaInf, "*.SF")) {
                for (Path s : signatures) Files.delete(s);
            }
        }
    }
}
