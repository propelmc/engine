package dev.propel.load;

import java.util.Arrays;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.TreeSet;
import org.bukkit.Server;
import org.bukkit.command.Command;
import org.bukkit.command.PluginCommand;
import org.bukkit.command.PluginIdentifiableCommand;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.PluginManager;

/**
 * Whose the server's commands are. Of plugins with the same command one gets it, and the others have it with their
 * prefix alone ({@code /mine:spawn}). Which one that is goes by the way that each registers it and by who comes
 * first, so late plugins may get what they don't at a start, and the other way round. Nothing in a server tells
 * how it would be there: whoever asks a started server too can compare the two.
 */
final class Commands {
    private final Server server;
    private final PluginManager manager;
    private final Map<String, Command> known;

    Commands(Server server) {
        this.server = server;
        manager = server.getPluginManager();
        known = server.getCommandMap().getKnownCommands();
    }

    /** All that a player can type, with the prefixed ones. The iterator of Paper's own map has the commands' names alone. */
    List<String> labels() {
        return known.keySet().stream().toList();
    }

    Command get(String label) {
        return known.get(label);
    }

    /** The plugin that {@code c} is of: some register one of a class of their own, which doesn't say it. Or null. */
    Plugin owner(Command c) {
        if (c instanceof PluginIdentifiableCommand of) return of.getPlugin();
        if (c == null) return null;
        ClassLoader from = c.getClass().getClassLoader();
        return Arrays.stream(manager.getPlugins())
                .filter(p -> p.getClass().getClassLoader() == from)
                .findFirst()
                .orElse(null);
    }

    /** An {@link Answer#shared} for each that more than one plugin has, always in the same order. */
    String shared() {
        Map<String, Map<String, TreeSet<String>>> all = new TreeMap<>();
        for (String label : labels()) {
            Command c = known.get(label);
            Plugin p = owner(c);
            if (p == null) continue;
            String plain = label.substring(label.indexOf(':') + 1);
            all.computeIfAbsent(plain, l -> new TreeMap<>())
                    .computeIfAbsent(p.getName(), n -> new TreeSet<>())
                    .add(how(c, plain));
        }
        StringBuilder lines = new StringBuilder();
        all.forEach((label, by) -> {
            if (by.size() < 2) return;
            Plugin has = owner(known.get(label));
            lines.append(Answer.shared(label, has == null ? "" : has.getName(), by));
        });
        return lines.toString();
    }

    /**
     * How {@code c} came to {@code label}, as far as that has a part in whose it is: a plugin that does it another
     * way may get another command. As Bukkit registers them, a command's own name goes before an alias, and else
     * the first one stays. One of Paper's lifecycle event, which is a class of the server's, comes after all others
     * at a start.
     */
    private String how(Command c, String label) {
        String own = c.getLabel();
        boolean isAlias = !own.substring(own.indexOf(':') + 1).equals(label);
        String by = "registered";
        if (!c.isRegistered()) {
            by = "put";
        } else if (c instanceof PluginCommand) {
            by = owner(c).getDescription().getCommands().containsKey(c.getName()) ? "declared" : by;
        } else if (c.getClass().getClassLoader() == server.getClass().getClassLoader()) {
            by = "lifecycle";
        }
        return by + (isAlias ? "-alias" : "");
    }
}
