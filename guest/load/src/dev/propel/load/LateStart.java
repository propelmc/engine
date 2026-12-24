package dev.propel.load;

import java.io.File;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.concurrent.Callable;
import java.util.logging.Level;
import java.util.logging.Logger;
import java.util.stream.Collectors;
import org.bukkit.Server;
import org.bukkit.World;
import org.bukkit.command.Command;
import org.bukkit.command.CommandMap;
import org.bukkit.command.FormattedCommandAlias;
import org.bukkit.command.defaults.HelpCommand;
import org.bukkit.event.Event;
import org.bukkit.event.server.ServerLoadEvent;
import org.bukkit.event.world.WorldInitEvent;
import org.bukkit.event.world.WorldLoadEvent;
import org.bukkit.help.HelpMap;
import org.bukkit.help.HelpTopic;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.PluginDescriptionFile;
import org.bukkit.plugin.PluginLoadOrder;
import org.bukkit.plugin.PluginManager;
import org.bukkit.plugin.RegisteredListener;

/**
 * What Paper does with its plugins as it starts, for those of a request, on the server's thread and in
 * the same order: {@code CraftServer.enablePlugins} and {@code MinecraftServer.initPostWorld}. Where a
 * start does something once, after the plugins, that is taken back first and done again after them:
 * else what the late plugins register would come second instead of first.
 *
 * <p>{@code README.md} says what stays different.
 */
final class LateStart implements Callable<List<Plugin>> {
    private final Internals paper;
    private final Staged request;
    private final Server server;
    private final PluginManager manager;
    private final CommandMap commands;
    private final HelpMap help;
    /** The plugins from before. */
    private final Set<Plugin> earlier;

    LateStart(Internals paper, Staged request) {
        this.paper = paper;
        this.request = request;
        server = paper.bukkit;
        manager = server.getPluginManager();
        commands = server.getCommandMap();
        help = server.getHelpMap();
        earlier = new HashSet<>(List.of(manager.getPlugins()));
    }

    /** The request's plugins, enabled, in the order that happened in. */
    @Override
    public List<Plugin> call() throws Exception {
        String names = request.jars.stream().map(j -> j.yml.getFullName()).collect(Collectors.joining(", "));
        Logger.getLogger("propel-load").info("Loading into the running server: " + names);
        paper.watchdog(false);
        try (Errors errors = Errors.listen()) {
            Map<String, HelpTopic> topics = clearHelp();
            unregisterLateCommands();

            List<PluginDescriptionFile> expected = request.expected();
            load(expected, errors);
            enable(PluginLoadOrder.STARTUP, errors);
            worldsAreThere();
            enable(PluginLoadOrder.POSTWORLD, errors);

            paper.setFallbackCommands(commands);
            try {
                paper.collectCommands(late()::contains);
            } catch (Exception e) {
                throw new Failure(e.getMessage() + ": " + root(e));
            }
            paper.registerServerAliases(commands);
            fillHelp(topics);
            tell(new ServerLoadEvent(ServerLoadEvent.LoadType.STARTUP), late());
            paper.syncCommands();

            List<Plugin> loaded = new ArrayList<>();
            for (Plugin p : late()) {
                if (expected.stream().anyMatch(yml -> yml.getName().equals(p.getName()))) loaded.add(p);
            }
            return loaded;
        } finally {
            paper.watchdog(true);
        }
    }

    /** The plugins that weren't there before: the request's, and what these have loaded themselves. */
    private List<Plugin> late() {
        return Arrays.stream(manager.getPlugins()).filter(p -> !earlier.contains(p)).toList();
    }

    private void load(List<PluginDescriptionFile> expected, Errors errors) throws Failure {
        paper.load(request.jars.stream().map(j -> j.file().toFile()).toArray(File[]::new));
        for (PluginJar jar : request.jars) {
            String name = jar.yml.getName();
            boolean isThere = late().stream().anyMatch(p -> p.getName().equals(name));
            if (expected.contains(jar.yml) && !isThere) {
                throw new Failure(name + " didn't load" + errors.about(jar.fileName(), name));
            }
        }
        // Paper goes on to enable such a plugin. Whoever sees it do that should see it at a start.
        String onLoad = errors.inOnLoad();
        if (onLoad != null) throw new Failure(onLoad);
    }

    private void enable(PluginLoadOrder when, Errors errors) throws Exception {
        for (Plugin p : late()) {
            if (p.isEnabled() || p.getDescription().getLoad() != when) continue;
            paper.enable(p);
            if (!p.isEnabled()) throw new Failure(p.getName() + " didn't enable" + errors.about(p.getName()));
        }
    }

    /** The worlds come after the plugins that load at {@code STARTUP}, which may wait for them. */
    private void worldsAreThere() {
        List<Plugin> waiting = late().stream()
                .filter(p -> p.getDescription().getLoad() == PluginLoadOrder.STARTUP)
                .toList();
        if (waiting.isEmpty()) return;
        List<World> worlds = List.copyOf(server.getWorlds());
        for (World w : worlds) tell(new WorldInitEvent(w), waiting);
        for (World w : worlds) tell(new WorldLoadEvent(w), waiting);
    }

    /** Calls the handlers of {@code plugins} alone, the others have had the event. As Paper does it. */
    private void tell(Event event, List<Plugin> plugins) {
        for (RegisteredListener listener : event.getHandlers().getRegisteredListeners()) {
            Plugin p = listener.getPlugin();
            if (!p.isEnabled() || !plugins.contains(p)) continue;
            try {
                listener.callEvent(event);
            } catch (Throwable e) {
                String what = "Could not pass event " + event.getEventName() + " to " + p.getDescription().getFullName();
                server.getLogger().log(Level.SEVERE, what, e);
            }
        }
    }

    /**
     * Unregisters what a start registers after the plugins' commands: Bukkit's {@code /help}, before
     * which a plugin's own has to come, and the aliases of {@code commands.yml}, which take the place of
     * a plugin's command.
     */
    private void unregisterLateCommands() {
        Map<String, Command> known = commands.getKnownCommands();
        for (String alias : server.getCommandAliases().keySet()) {
            String name = alias.toLowerCase(Locale.ROOT);
            if (known.get(name) instanceof FormattedCommandAlias) known.remove(name);
        }
        for (String name : List.of("help", "?", "bukkit:help", "bukkit:?")) {
            if (known.get(name) instanceof HelpCommand) known.remove(name);
        }
    }

    /** {@code /help} as a start has it before the plugins; returns what there was, by name. */
    private Map<String, HelpTopic> clearHelp() throws Exception {
        Map<String, HelpTopic> topics = new LinkedHashMap<>();
        for (HelpTopic t : help.getHelpTopics()) topics.put(t.getName(), t);
        help.clear();
        paper.initializeGeneralTopics(help);
        return topics;
    }

    /** Gives each command a topic, but where a plugin has made one. The first with a name stays. */
    private void fillHelp(Map<String, HelpTopic> before) throws Exception {
        if (earlier.isEmpty()) {
            paper.initializeCommands(help);
            return;
        }
        ClassLoader own = HelpTopic.class.getClassLoader();
        for (HelpTopic t : before.values()) {
            if (t.getClass().getClassLoader() != own) help.addTopic(t);
        }
        paper.initializeCommands(help);
        // Those that an earlier plugin made with Bukkit's own classes.
        before.values().forEach(help::addTopic);
    }

    private static Throwable root(Throwable e) {
        for (int i = 0; i < 20 && e.getCause() != null; i++) e = e.getCause();
        return e;
    }
}
