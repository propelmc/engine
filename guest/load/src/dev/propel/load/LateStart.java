package dev.propel.load;

import java.io.File;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashMap;
import java.util.HashSet;
import java.util.LinkedHashMap;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.logging.Level;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import org.bukkit.Server;
import org.bukkit.World;
import org.bukkit.command.Command;
import org.bukkit.command.CommandMap;
import org.bukkit.command.FormattedCommandAlias;
import org.bukkit.command.PluginCommand;
import org.bukkit.command.PluginIdentifiableCommand;
import org.bukkit.command.defaults.HelpCommand;
import org.bukkit.event.Event;
import org.bukkit.event.HandlerList;
import org.bukkit.event.entity.CreatureSpawnEvent;
import org.bukkit.event.entity.EntitySpawnEvent;
import org.bukkit.event.server.ServerLoadEvent;
import org.bukkit.event.world.WorldInitEvent;
import org.bukkit.event.world.WorldLoadEvent;
import org.bukkit.generator.BlockPopulator;
import org.bukkit.help.HelpMap;
import org.bukkit.help.HelpTopic;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.PluginDescriptionFile;
import org.bukkit.plugin.PluginLoadOrder;
import org.bukkit.plugin.PluginManager;
import org.bukkit.plugin.RegisteredListener;
import org.bukkit.plugin.RegisteredServiceProvider;

/**
 * What Paper does with its plugins as it starts, for those of a request, on the server's thread and in
 * the same order: {@code CraftServer.enablePlugins} and {@code MinecraftServer.initPostWorld}. Where a
 * start does something once, after the plugins, that is taken back first and done again after them:
 * else what the late plugins register would come second instead of first.
 *
 * <p>{@code README.md} says what stays different.
 */
final class LateStart {
    private final Internals paper;
    private final Staged request;
    private final Errors errors;
    private final Server server;
    private final PluginManager manager;
    private final CommandMap commands;
    private final HelpMap help;
    /** The plugins from before. */
    private final Set<Plugin> earlier;
    /** Those of them that ran. */
    private final List<Plugin> running;
    /** Their commands, by label. */
    private final Map<String, Command> theirs = new HashMap<>();
    /** What each world's new land gets from plugins. */
    private final Map<World, List<BlockPopulator>> populators = new HashMap<>();
    /** The request's plugins, in the order they were enabled in. */
    private final List<Plugin> loaded = new ArrayList<>();
    /** What a start would have made another server of, and which of the request's plugins does it. */
    private final Map<String, String> unlike = new LinkedHashMap<>();

    LateStart(Internals paper, Staged request, Errors errors) {
        this.paper = paper;
        this.request = request;
        this.errors = errors;
        server = paper.bukkit;
        manager = server.getPluginManager();
        commands = server.getCommandMap();
        help = server.getHelpMap();
        earlier = new HashSet<>(List.of(manager.getPlugins()));
        running = earlier.stream().filter(Plugin::isEnabled).toList();
    }

    /** What {@link #check} compares with, before anything is changed. */
    private void rememberCommands() {
        Map<String, Command> known = commands.getKnownCommands();
        for (String label : labels(known)) {
            Command c = known.get(label);
            if (earlier.contains(owner(c))) theirs.put(label, c);
        }
    }

    /** All labels in {@code known}. The iterator of Paper's own map names each command instead, by its name alone. */
    private static List<String> labels(Map<String, Command> known) {
        return known.keySet().stream().toList();
    }

    void run() throws Exception {
        String names = request.jars.stream().map(j -> j.yml.getFullName()).collect(Collectors.joining(", "));
        Loading.LOG.info("Loading into the running server: " + names);
        paper.watchdog(false);
        errors.loadedBy(Thread.currentThread());
        try {
            rememberCommands();
            Map<String, HelpTopic> topics = clearHelp();
            Map<String, Command> aliases = unregisterLateCommands();
            List<World> worlds = List.copyOf(server.getWorlds());
            for (World w : worlds) populators.put(w, List.copyOf(w.getPopulators()));

            List<PluginDescriptionFile> expected = request.expected();
            load(expected);
            enable(PluginLoadOrder.STARTUP);
            worldsAreThere(worlds);
            enable(PluginLoadOrder.POSTWORLD);

            paper.setFallbackCommands(commands);
            if (paper.aliasesComeFirst) registerAliases(aliases);
            try {
                paper.collectCommands(late()::contains);
            } catch (Exception e) {
                // A start ends with it, and has it in the log.
                Loading.LOG.log(Level.SEVERE, e.getMessage(), e);
                throw new Failure(e.getMessage() + ": " + root(e));
            }
            if (!paper.aliasesComeFirst) registerAliases(aliases);
            fillHelp(topics);
            tell(new ServerLoadEvent(ServerLoadEvent.LoadType.STARTUP), late());
            Event last = paper.newRegionsInitEvent();
            if (last != null) tell(last, late());
            paper.syncCommands();

            for (Plugin p : late()) {
                if (expected.stream().anyMatch(yml -> yml.getName().equals(p.getName()))) loaded.add(p);
            }
        } finally {
            errors.loadedBy(null);
            paper.watchdog(true);
        }
    }

    /** That all still run a tick later, and so do those from before. What they have come too late for. */
    void check() throws Failure {
        for (Plugin p : loaded) {
            if (!p.isEnabled()) {
                throw new Failure(p.getName(), p.getName() + " was disabled within a tick" + errors.about(p.getDescription(), null));
            }
        }
        for (Plugin p : running) {
            if (!p.isEnabled()) throw new Failure(p.getName() + ", which ran before, was disabled");
        }
        late().forEach(this::missedAtItsStart);
        sharedCommands();
    }

    /**
     * What {@code p} does for a server as that begins, whose land around the spawn is there, and whose other
     * plugins have looked for what they need.
     */
    private void missedAtItsStart(Plugin p) {
        ClassLoader own = p.getClass().getClassLoader();
        String name = p.getName();
        String land = ", and the land around the spawn is there already";
        if (paper.generation.stream().flatMap(LateStart::handlers).anyMatch(l -> l.getPlugin() == p)) {
            unlike.put(name + " takes part in how land is generated" + land, name);
        }
        populators.forEach((world, before) -> {
            for (BlockPopulator b : world.getPopulators()) {
                if (b.getClass().getClassLoader() == own && !before.contains(b)) {
                    unlike.put(name + " adds something to new land in " + world.getName() + land, name);
                }
            }
        });
        if (!running.isEmpty()) {
            for (RegisteredServiceProvider<?> r : server.getServicesManager().getRegistrations(p)) {
                // Whoever uses a class of its own needs it, and so is there after it.
                if (late().stream().noneMatch(l -> l.getClass().getClassLoader() == r.getService().getClassLoader())) {
                    String service = r.getService().getSimpleName();
                    unlike.put(name + " offers " + service + " to plugins that have looked for it already", name);
                }
            }
        }
    }

    /**
     * Of two plugins with the same command one has it, and which that is goes by who registers it first and by
     * what way: at a start those of Paper's lifecycle event come after all others and take their place. Here
     * the plugins from before are always first, and never asked again. So a late one has taken a command of
     * theirs, or it has it with its prefix alone, where a start may do otherwise.
     */
    private void sharedCommands() {
        Map<String, Command> known = commands.getKnownCommands();
        for (String label : labels(known)) {
            Command late = known.get(label);
            Plugin p = owner(late);
            if (p == null || earlier.contains(p)) continue;
            String plain = label.substring(label.indexOf(':') + 1);
            boolean isTaken = theirs.containsKey(label);
            Command early = isTaken ? theirs.get(label) : known.get(plain);
            Plugin other = owner(early);
            if (other == null || !earlier.contains(other) || isAsAtAStart(late, early, plain, isTaken)) continue;
            String which = isTaken ? ", which it took from " : ", and so has ";
            unlike.put(p.getName() + " has a command /" + plain + which + other.getName(), p.getName());
        }
    }

    /**
     * Whether it goes the same way at a start, whichever of the two plugins is enabled first there. That can
     * only be told where the commands of both are from their {@code plugin.yml}: these are registered as the
     * plugin is enabled, and a command's own name goes before an alias.
     */
    private boolean isAsAtAStart(Command late, Command early, String label, boolean isTaken) {
        if (!isDeclared(late) || !isDeclared(early)) return false;
        if (isTaken) return true;
        PluginDescriptionFile yml = owner(late).getDescription();
        PluginDescriptionFile other = owner(early).getDescription();
        boolean isAfter = other.getLoad().compareTo(yml.getLoad()) < 0
                || names(yml.getDepend(), other)
                || names(yml.getSoftDepend(), other)
                || names(other.getLoadBefore(), yml);
        return isAfter || (!late.getName().equalsIgnoreCase(label) && early.getName().equalsIgnoreCase(label));
    }

    private boolean isDeclared(Command c) {
        return c instanceof PluginCommand && owner(c).getDescription().getCommands().containsKey(c.getName());
    }

    /** The plugin that {@code c} is of: some register one of a class of their own, which doesn't say it. Or null. */
    private Plugin owner(Command c) {
        if (c instanceof PluginIdentifiableCommand of) return of.getPlugin();
        if (c == null) return null;
        ClassLoader from = c.getClass().getClassLoader();
        return Arrays.stream(manager.getPlugins())
                .filter(p -> p.getClass().getClassLoader() == from)
                .findFirst()
                .orElse(null);
    }

    private static Stream<RegisteredListener> handlers(HandlerList event) {
        return Arrays.stream(event.getRegisteredListeners());
    }

    /**
     * Whether {@code l}, of the list {@code event}, hears of new land or of creatures: whoever wants an item's or
     * an arrow's event is in the same list as these.
     */
    private static boolean isForLandOrCreatures(HandlerList event, RegisteredListener l) {
        if (event != EntitySpawnEvent.getHandlerList()) return true;
        List<Class<?>> spawns;
        try {
            spawns = Arrays.stream(l.getListener().getClass().getDeclaredMethods())
                    .filter(m -> m.getParameterCount() == 1)
                    .<Class<?>>map(m -> m.getParameterTypes()[0])
                    .filter(EntitySpawnEvent.class::isAssignableFrom)
                    .toList();
        } catch (LinkageError e) {
            // A method of its class names one that isn't there, so it can't be told.
            return true;
        }
        return spawns.isEmpty() || spawns.contains(EntitySpawnEvent.class) || spawns.contains(CreatureSpawnEvent.class);
    }

    /** See {@link Answer#unlike}: what, and whose. Known once {@link #check} is over. */
    Map<String, String> unlike() {
        return unlike;
    }

    /** The plugins from before that don't run. They didn't before either ({@link #check}). */
    List<Plugin> off() {
        return earlier.stream().filter(p -> !p.isEnabled()).toList();
    }

    List<Plugin> loaded() {
        return loaded;
    }

    /**
     * What else may be otherwise than after a start: orders that came too late, as the one of the two runs
     * already, what a plugin would have heard of new land, and the errors that the plugins logged.
     */
    List<String> problems() {
        List<String> problems = new ArrayList<>();
        for (Plugin e : earlier) {
            PluginDescriptionFile old = e.getDescription();
            for (Plugin p : late()) {
                PluginDescriptionFile yml = p.getDescription();
                if (names(yml.getLoadBefore(), old) || names(old.getSoftDepend(), yml)) {
                    String order = yml.getName() + " comes before " + old.getName();
                    problems.add("at a start " + order + ", which runs already");
                }
            }
        }
        for (Plugin p : late()) {
            boolean hears = paper.newLand.stream()
                    .anyMatch(e -> handlers(e).anyMatch(l -> l.getPlugin() == p && isForLandOrCreatures(e, l)));
            if (hears) problems.add(p.getName() + " didn't hear of the land around the spawn, nor of the mobs there");
        }
        problems.addAll(errors.of(late().stream().map(Plugin::getDescription).toList()));
        return problems;
    }

    /** Whether one of {@code names} is the plugin {@code yml}, or what it provides. */
    private static boolean names(List<String> names, PluginDescriptionFile yml) {
        return Stream.concat(Stream.of(yml.getName()), yml.getProvides().stream())
                .map(Staged::key)
                .anyMatch(key -> names.stream().map(Staged::key).anyMatch(key::equals));
    }

    /** The plugins that weren't there before: the request's, and what these have loaded themselves. */
    private List<Plugin> late() {
        return Arrays.stream(manager.getPlugins()).filter(p -> !earlier.contains(p)).toList();
    }

    private void load(List<PluginDescriptionFile> expected) throws Failure {
        paper.load(request.jars.stream().map(j -> j.file().toFile()).toArray(File[]::new));
        for (PluginJar jar : request.jars) {
            String name = jar.yml.getName();
            boolean isThere = late().stream().anyMatch(p -> p.getName().equals(name));
            if (expected.contains(jar.yml) && !isThere) {
                throw new Failure(name, name + " didn't load" + errors.about(jar.yml, jar.fileName()));
            }
        }
        // Paper goes on to enable such a plugin. Whoever sees it do that should see it at a start.
        String onLoad = errors.inOnLoad();
        if (onLoad != null) throw new Failure(onLoad);
    }

    private void enable(PluginLoadOrder when) throws Exception {
        for (Plugin p : late()) {
            if (p.isEnabled() || p.getDescription().getLoad() != when) continue;
            paper.enable(p);
            if (!p.isEnabled()) {
                throw new Failure(p.getName(), p.getName() + " didn't enable" + errors.about(p.getDescription(), null));
            }
        }
    }

    /**
     * The {@code worlds} come after the plugins that load at {@code STARTUP}, which may wait for them. No
     * plugin can make another before they are there.
     */
    private void worldsAreThere(List<World> worlds) throws Failure {
        if (server.getWorlds().size() > worlds.size()) {
            throw new Failure("one of the plugins made a world before those of a starting server are there");
        }
        List<Plugin> waiting = late().stream()
                .filter(p -> p.getDescription().getLoad() == PluginLoadOrder.STARTUP)
                .toList();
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
                String whom = p.getDescription().getFullName();
                server.getLogger().log(Level.SEVERE, "Could not pass event " + event.getEventName() + " to " + whom, e);
            }
        }
    }

    /**
     * Unregisters what a start registers after the plugins' commands: Bukkit's {@code /help}, before
     * which a plugin's own has to come, and the aliases of {@code commands.yml}, which take the place of
     * a plugin's command. Returns the aliases there were.
     */
    private Map<String, Command> unregisterLateCommands() {
        Map<String, Command> known = commands.getKnownCommands();
        Map<String, Command> aliases = new LinkedHashMap<>();
        for (String alias : server.getCommandAliases().keySet()) {
            String name = alias.toLowerCase(Locale.ROOT);
            if (known.get(name) instanceof FormattedCommandAlias a) {
                known.remove(name);
                aliases.put(name, a);
            }
        }
        for (String name : List.of("help", "?", "bukkit:help", "bukkit:?")) {
            if (known.get(name) instanceof HelpCommand) known.remove(name);
        }
        return aliases;
    }

    /**
     * Registers the aliases of {@code commands.yml}. One is for commands that are there, and that may be
     * another alias, or a command of the server's that such a one has taken the place of. So those from
     * {@code before} are put back first.
     */
    private void registerAliases(Map<String, Command> before) throws Exception {
        Map<String, Command> known = commands.getKnownCommands();
        // Not `putIfAbsent`: Paper's map is a HashMap that stays empty, and passes on only the plain calls.
        for (Map.Entry<String, Command> alias : before.entrySet()) {
            if (known.get(alias.getKey()) == null) known.put(alias.getKey(), alias.getValue());
        }
        paper.registerServerAliases(commands);
        for (String name : before.keySet()) {
            if (!(known.get(name) instanceof FormattedCommandAlias)) {
                throw new Failure("the alias /" + name + " of commands.yml is gone");
            }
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
