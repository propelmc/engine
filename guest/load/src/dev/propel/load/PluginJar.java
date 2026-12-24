package dev.propel.load;

import java.io.IOException;
import java.io.InputStream;
import java.io.OutputStream;
import java.nio.file.DirectoryStream;
import java.nio.file.FileSystem;
import java.nio.file.FileSystems;
import java.nio.file.Files;
import java.nio.file.Path;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Objects;
import java.util.Set;
import java.util.jar.Attributes;
import java.util.jar.JarFile;
import java.util.jar.Manifest;
import java.util.zip.ZipEntry;
import org.bukkit.plugin.InvalidDescriptionException;
import org.bukkit.plugin.PluginDescriptionFile;
import org.yaml.snakeyaml.error.YAMLException;

/** One plugin's jar and what it says of itself. */
final class PluginJar {
    private static final String PAPER = "paper-plugin.yml";
    private static final String BUKKIT = "plugin.yml";
    private static final String NAMES = "paperweight-mappings-namespace";

    /** What of a {@code plugin.yml} only tells people something, or Folia. */
    private static final Set<String> FOR_PEOPLE =
            Set.of("description", "author", "authors", "contributors", "website", "folia-supported");

    /** What of it {@link #difference} compares. */
    private static final Set<String> COMPARED = Set.of(
            "name", "main", "version", "prefix", "api-version", "load", "default-permission", "permissions",
            "provides", "depend", "softdepend", "loadbefore");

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
    static PluginJar read(Path file) throws IOException, Refusal {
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
        if (isPaper) dropPaperHalf(file);
        return new PluginJar(file, yml);
    }

    /**
     * Refuses a Paper plugin whose {@code plugin.yml} isn't there or says anything else of what it is and
     * needs: as Bukkit's it would be another plugin.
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
        String differs = difference(paper, bukkit);
        if (differs != null) {
            throw new Refusal(jar + " is a Paper plugin, and its plugin.yml isn't the same one (" + differs + ")");
        }
    }

    /** Where the two aren't the same, null if they are. */
    private static String difference(Map<?, ?> paper, Map<?, ?> bukkit) {
        // Commands, libraries or whatever else a Paper plugin gets no other way than by its code.
        for (Object key : bukkit.keySet()) {
            if (!FOR_PEOPLE.contains(key) && !COMPARED.contains(key)) return String.valueOf(key);
        }
        // Without it Bukkit takes the plugin for one from before 1.13, and changes its code.
        if (bukkit.get("api-version") == null) return "api-version";
        for (String key : List.of("name", "main", "version", "prefix", "api-version")) {
            if (!Objects.toString(paper.get(key)).equals(Objects.toString(bukkit.get(key)))) return key;
        }
        if (!word(paper, "load", "postworld").equals(word(bukkit, "load", "postworld"))) return "load";
        if (!word(paper, "defaultPerm", "op").equals(word(bukkit, "default-permission", "op"))) {
            return "default-permission";
        }
        if (!table(paper.get("permissions")).equals(table(bukkit.get("permissions")))) return "permissions";
        if (!names(paper, "provides").equals(names(bukkit, "provides"))) return "provides";
        return dependenciesAreTheSame(paper, bukkit) ? null : "dependencies";
    }

    private static boolean dependenciesAreTheSame(Map<?, ?> paper, Map<?, ?> bukkit) {
        // The form that Paper had first, all lists. It is rare by now.
        if (paper.get("load-before") != null || paper.get("load-after") != null) return false;
        Object all = paper.get("dependencies");
        if (all != null && !(all instanceof Map<?, ?>)) return false;
        Set<String> depend = new HashSet<>();
        Set<String> soft = new HashSet<>();
        Set<String> before = new HashSet<>();
        for (Map.Entry<?, ?> named : table(table(all).get("server")).entrySet()) {
            Map<?, ?> how = table(named.getValue());
            boolean required = !word(how, "required", "true").equals("false");
            boolean loadsAfter = word(how, "load", "omit").equals("after");
            // Bukkit's sees the classes of all that it names, and what it needs is there before it.
            if (word(how, "join-classpath", "true").equals("false") || required && loadsAfter) return false;
            (required ? depend : loadsAfter ? before : soft).add(Staged.key(String.valueOf(named.getKey())));
        }
        return depend.equals(names(bukkit, "depend"))
                && soft.equals(names(bukkit, "softdepend"))
                && before.equals(names(bukkit, "loadbefore"));
    }

    /** The value of {@code key}, whose case doesn't count; {@code other} without one. */
    private static String word(Map<?, ?> yml, String key, String other) {
        return Objects.toString(yml.get(key), other).toLowerCase(Locale.ROOT);
    }

    private static Map<?, ?> table(Object value) {
        return value instanceof Map<?, ?> table ? table : Map.of();
    }

    private static Set<String> names(Map<?, ?> yml, String key) {
        Set<String> names = new HashSet<>();
        if (yml.get(key) instanceof List<?> list) list.forEach(n -> names.add(Staged.key(String.valueOf(n))));
        return names;
    }

    private static Map<?, ?> yaml(JarFile jar, String entry) throws IOException {
        ZipEntry found = jar.getEntry(entry);
        return found == null ? null : Yml.read(jar.getInputStream(found));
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
