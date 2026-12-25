package dev.propel.load;

import com.mojang.brigadier.tree.CommandNode;
import java.util.ArrayList;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.TreeMap;
import java.util.TreeSet;
import java.util.stream.Stream;
import org.bukkit.command.Command;
import org.bukkit.command.PluginCommand;
import org.bukkit.command.PluginIdentifiableCommand;
import org.bukkit.plugin.Plugin;

/**
 * Whose the server's commands are, at one moment. Of plugins with the same command one gets it, and the others have
 * it with their prefix alone ({@code /mine:spawn}). Which one that is goes by the way that each registers it and by
 * who comes first, so late plugins may get what they don't at a start, and the other way round. Nothing in a server
 * tells how it would be there: whoever asks a started server too can compare the two.
 *
 * <p>All that want {@code /spawn} are known by their prefixes, which Bukkit and Paper give each command. The one
 * that has it is known by what it does: that is the same as with its prefix. The class of a command doesn't say
 * whose it is, as a plugin may register one of a class of another plugin's, or of a library's.
 */
final class Commands {
    private final Internals paper;
    private final Map<String, Command> all = new HashMap<>();
    /** By name in lower case, which is the prefix of its commands. */
    private final Map<String, Plugin> plugins = new HashMap<>();
    /** The labels that a plugin asked for as other names of a command, in Paper's lifecycle event. */
    private final Set<String> otherNames = new HashSet<>();
    /** Those of plugins, by label: whose each is, and what it does: nothing if it is {@linkplain #gone}. */
    private final Map<String, Map.Entry<String, List<Object>>> theirs = new TreeMap<>();

    private final StringBuilder shared = new StringBuilder();
    private final Map<String, List<String>> unlike = new LinkedHashMap<>();

    Commands(Internals paper) throws Exception {
        this.paper = paper;
        for (Plugin p : paper.bukkit.getPluginManager().getPlugins()) {
            plugins.put(p.getName().toLowerCase(Locale.ROOT), p);
        }
        Map<String, Command> known = paper.bukkit.getCommandMap().getKnownCommands();
        // The iterator of Paper's own map has the commands' names alone.
        for (String label : known.keySet().stream().toList()) {
            Command c = known.get(label);
            if (c != null) all.put(label, c);
        }
        CommandNode<?> registered = paper.registeredCommands();
        CommandNode<?> run = paper.runCommands();
        all.forEach((label, c) -> {
            if (isLifecycles(c)) otherNames.addAll(c.getAliases());
            List<Object> does = does(c, registered.getChild(label), run.getChild(label));
            if (isPlugins(label, does)) theirs.put(label, Map.entry(whose(label, does), does));
        });
        plugins.values().stream().filter(Plugin::isEnabled).forEach(this::gone);
    }

    /**
     * What {@code p} declares in its {@code plugin.yml} and has neither by its name nor with the prefix, as somebody
     * has taken both away: nothing else shows that it wanted it.
     */
    private void gone(Plugin p) {
        for (String declared : p.getDescription().getCommands().keySet()) {
            String name = declared.toLowerCase(Locale.ROOT);
            String label = p.getName().toLowerCase(Locale.ROOT) + ':' + name;
            // Bukkit takes none with a colon.
            boolean isGone = name.indexOf(':') < 0 && !all.containsKey(name) && !all.containsKey(label);
            if (isGone) theirs.put(label, Map.entry(p.getName(), List.of()));
        }
    }

    /** What {@link #compare} needs to know of them later, in classes that every request has. */
    Map<String, Map.Entry<String, List<Object>>> ofPlugins() {
        return theirs;
    }

    /** An {@link Answer#shared} for each that more than one plugin wants, always in the same order. */
    String shared() {
        return shared.toString();
    }

    /** What no start can be compared with ({@link Answer#unlike}): what, and whose it is. */
    Map<String, List<String>> unlike() {
        return unlike;
    }

    /**
     * Finds what is shared and what is unlike, of all commands, or of those that are otherwise than they were {@code
     * before} plugins came to a server that ran.
     */
    void compare(Map<String, Map.Entry<String, List<Object>>> before) {
        Map<String, List<String>> prefixed = prefixed();
        if (before != null) {
            before.forEach((label, was) -> {
                String by = taker(label, was, prefixed);
                if (by != null) taken(label, was, by);
            });
        }
        prefixed.forEach((name, labels) -> {
            boolean isAsBefore = before != null
                    && isSame(theirs.get(name), before.get(name))
                    && labels.stream().allMatch(l -> isSame(theirs.get(l), before.get(l)));
            if (!isAsBefore) who(name, labels, before);
        });
    }

    /**
     * Finds what a late plugin that came since {@code before} took from another late one. If the two don't name each
     * other, a start may enable them the other way round.
     */
    void takenSince(Map<String, Map.Entry<String, List<Object>>> before) {
        Map<String, List<String>> prefixed = prefixed();
        before.forEach((label, was) -> {
            boolean isThere = theirs.containsKey(label) && all.containsKey(label);
            String by = isThere ? taker(label, was, prefixed) : null;
            if (by != null) taken(label, was, by);
        });
    }

    /** The labels with a prefix, by what they are without. */
    private Map<String, List<String>> prefixed() {
        Map<String, List<String>> prefixed = new TreeMap<>();
        for (String label : theirs.keySet()) {
            if (label.indexOf(':') >= 0) {
                prefixed.computeIfAbsent(name(label), n -> new ArrayList<>()).add(label);
            }
        }
        return prefixed;
    }

    /**
     * Who has taken {@code label}, which {@code was} at before, or "" if nobody knows. Null: it is there still or was
     * gone before, or its plugin has it with a prefix, which shows that it wanted it, or has put another one of its own
     * there. All of Paper's lifecycle event are new after a {@code minecraft:reload}, for one.
     */
    private String taker(String label, Map.Entry<String, List<Object>> was, Map<String, List<String>> prefixed) {
        Map.Entry<String, List<Object>> now = theirs.get(label);
        if (isSame(now, was) || was.getValue().isEmpty()) return null;
        String owner = was.getKey();
        List<String> labels = prefixed.getOrDefault(name(label), List.of());
        boolean isSeen = labels.stream()
                .map(theirs::get)
                .anyMatch(l -> isSame(l, was) || l.getKey().equals(owner) && isAllOf(owner, l.getValue()));
        if (label.indexOf(':') < 0 && isSeen) return null;
        if (now == null) return "";
        String by = labels.stream()
                .filter(l -> isSame(theirs.get(l), now))
                .map(l -> theirs.get(l).getKey())
                .findFirst()
                .orElse(now.getKey());
        if (!by.equals(owner)) return by;
        // That goes by the prefix, which another plugin can use too.
        List<Object> added = added(now, Stream.of(was));
        if (isAllOf(owner, added)) return null;
        return shown(added.stream()).filter(p -> !p.equals(owner)).findFirst().orElse("");
    }

    private void taken(String label, Map.Entry<String, List<Object>> was, String by) {
        String what = (by.isEmpty() ? "somebody" : by) + " took the command /" + label + " from " + was.getKey();
        unlike.put(what, List.of(by, was.getKey()));
    }

    /** Who has the command {@code name}, of those that want it, with its {@code labels}. */
    private void who(String name, List<String> labels, Map<String, Map.Entry<String, List<Object>>> before) {
        Map.Entry<String, List<Object>> it = theirs.get(name);
        TreeMap<String, TreeSet<String>> by = new TreeMap<>();
        String has = null;
        for (String label : labels) {
            Map.Entry<String, List<Object>> one = theirs.get(label);
            by.computeIfAbsent(one.getKey(), p -> new TreeSet<>()).add(how(label));
            if (has == null && isSame(it, one)) has = one.getKey();
        }
        // One plugin may have two for the same name, of which the last one is there with the prefix.
        if (has == null && it != null && by.containsKey(named(it))) has = named(it);
        List<Map.Entry<String, List<Object>>> known = new ArrayList<>(labels.stream().map(theirs::get).toList());
        // Nobody else wants it, and nobody else has put anything there.
        if (has == null && it != null && by.size() == 1 && isAllOf(by.firstKey(), added(it, known.stream()))) return;
        boolean isUnknown = it != null && has == null;
        boolean isGone = !all.containsKey(name);
        if (by.size() < 2 && !isUnknown && !isGone) return;
        if (isUnknown && before != null) {
            // Whoever has something there that none of them has with its prefix, else one that came to it now.
            if (before.containsKey(name)) known.add(before.get(name));
            Stream<String> changed = labels.stream()
                    .filter(l -> !isSame(theirs.get(l), before.get(l)))
                    .map(l -> theirs.get(l).getKey());
            String late = Stream.concat(shown(added(it, known.stream()).stream()), changed).findFirst().orElse("");
            String who = String.join(" and ", by.keySet());
            Stream<String> others = by.keySet().stream().filter(p -> !p.equals(late));
            unlike.put(
                    "nothing tells whose the command /" + name + " is, which " + who + " registered",
                    Stream.concat(Stream.of(late), others).toList());
            return;
        }
        shared.append(Answer.shared(name, isUnknown ? Answer.UNKNOWN : has == null ? "" : has, by));
    }

    /**
     * How the command came to {@code label}, as far as that has a part in whose it is: a plugin that does it another
     * way may get another command. As Bukkit registers them, a command's own name goes before an alias, and else
     * the first one stays. One of Paper's lifecycle event comes after all others at a start.
     */
    private String how(String label) {
        Command c = all.get(label);
        if (c == null) return "declared";
        boolean isAlias = !name(c.getLabel()).equals(name(label));
        String by = "registered";
        if (paper.isNode(c)) {
            by = isLifecycles(c) ? "lifecycle" : "node";
            isAlias = otherNames.contains(label);
        } else if (!c.isRegistered()) {
            by = "put";
        } else if (c instanceof PluginCommand p) {
            by = p.getPlugin().getDescription().getCommands().containsKey(c.getName()) ? "declared" : by;
        }
        return by + (isAlias ? "-alias" : "");
    }

    /** Without the prefix. */
    private static String name(String label) {
        return label.substring(label.indexOf(':') + 1);
    }

    private boolean isLifecycles(Command c) {
        return paper.isNode(c) && c instanceof PluginIdentifiableCommand;
    }

    /** The plugin that {@code label} has the prefix of. */
    private Plugin prefixed(String label) {
        int colon = label.indexOf(':');
        return colon < 0 ? null : plugins.get(label.substring(0, colon));
    }

    /** The plugin whose name {@code one} itself says, as most of Bukkit's commands do, or "". */
    private static String named(Map.Entry<String, List<Object>> one) {
        Object first = one.getValue().isEmpty() ? null : one.getValue().getFirst();
        boolean isAlone = one.getValue().stream().allMatch(o -> o == first);
        return isAlone && first instanceof PluginIdentifiableCommand of && of.getPlugin() != null
                ? of.getPlugin().getName()
                : "";
    }

    /** What {@code now} does that none of the {@code others} do. */
    private static List<Object> added(
            Map.Entry<String, List<Object>> now, Stream<Map.Entry<String, List<Object>>> others) {
        List<Object> known = others.flatMap(o -> o.getValue().stream()).toList();
        return now.getValue().stream()
                .filter(o -> known.stream().noneMatch(k -> k == o))
                .toList();
    }

    /**
     * Whether all {@code things} show that they are {@code plugin}'s. Where there are none, something is gone, and
     * nothing says by whom.
     */
    private boolean isAllOf(String plugin, List<Object> things) {
        return !things.isEmpty() && things.stream().allMatch(o -> shown(Stream.of(o)).anyMatch(plugin::equals));
    }

    private boolean isPlugins(String label, List<Object> does) {
        ClassLoader own = paper.bukkit.getClass().getClassLoader();
        return all.get(label) instanceof PluginIdentifiableCommand
                || prefixed(label) != null
                || does.stream().map(o -> o.getClass().getClassLoader()).anyMatch(l -> l != null && l != own);
    }

    /** By the prefix if a plugin has that name, else as far as the classes say. */
    private String whose(String label, List<Object> does) {
        Plugin p = prefixed(label);
        if (p == null && all.get(label) instanceof PluginIdentifiableCommand of) p = of.getPlugin();
        if (p != null) return p.getName();
        int colon = label.indexOf(':');
        return shown(does.stream()).findFirst().orElse(colon < 0 ? "" : label.substring(0, colon));
    }

    /** The plugins that {@code things} show they are of: the one that each names, else that of its class. */
    private Stream<String> shown(Stream<Object> things) {
        return things.flatMap(o -> o instanceof PluginIdentifiableCommand of && of.getPlugin() != null
                ? Stream.of(of.getPlugin().getName())
                : plugins.values().stream()
                        .filter(p -> p.getClass().getClassLoader() == o.getClass().getClassLoader())
                        .map(Plugin::getName));
    }

    /**
     * What there is to run at a label: {@code c}, or what a plugin made of nodes. One that adds its own nodes to the
     * dispatcher itself may add them to another's command there, which Bukkit's map ({@code registered}) doesn't show.
     */
    private List<Object> does(Command c, CommandNode<?> registered, CommandNode<?> run) {
        List<Object> does = new ArrayList<>();
        if (registered == null || run == null) {
            does.add(c);
        } else {
            add(run, paper.isNode(c) ? null : registered.getCommand(), c, does);
        }
        return does;
    }

    /** {@code own}: what runs {@code c}, another one for each label. */
    private static void add(CommandNode<?> node, Object own, Command c, List<Object> does) {
        Object runs = node.getCommand();
        if (runs != null) does.add(runs == own ? c : runs);
        if (node.getRedirect() != null) does.add(node.getRedirect());
        for (CommandNode<?> child : node.getChildren()) add(child, own, c, does);
    }

    /** Whether both are there and do the same, or neither is. */
    private static boolean isSame(Map.Entry<String, List<Object>> a, Map.Entry<String, List<Object>> b) {
        if (a == null || b == null) return a == b;
        List<Object> one = a.getValue(), two = b.getValue();
        if (one.size() != two.size()) return false;
        for (int i = 0; i < one.size(); i++) if (one.get(i) != two.get(i)) return false;
        return true;
    }
}
