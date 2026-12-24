package dev.propel.load;

import java.io.IOException;
import java.io.InputStream;
import java.util.Map;
import org.yaml.snakeyaml.LoaderOptions;
import org.yaml.snakeyaml.Yaml;
import org.yaml.snakeyaml.constructor.SafeConstructor;

/** A YAML file as the tables, lists and values in it. */
final class Yml {
    private Yml() {}

    /** The table that {@code from} is, empty for an empty file. */
    static Map<?, ?> read(InputStream from) throws IOException {
        try (from) {
            Object yml = new Yaml(new SafeConstructor(new LoaderOptions())).load(from);
            if (yml == null) return Map.of();
            if (yml instanceof Map<?, ?> table) return table;
            throw new IOException("no table: " + yml);
        }
    }
}
