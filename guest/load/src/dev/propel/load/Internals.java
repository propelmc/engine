package dev.propel.load;

import com.mojang.brigadier.CommandDispatcher;
import com.mojang.brigadier.tree.CommandNode;
import java.io.File;
import java.lang.reflect.Constructor;
import java.lang.reflect.Field;
import java.lang.reflect.InvocationTargetException;
import java.lang.reflect.Method;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.concurrent.ExecutionException;
import java.util.concurrent.Executor;
import java.util.concurrent.FutureTask;
import java.util.function.Predicate;
import org.bukkit.Bukkit;
import org.bukkit.Server;
import org.bukkit.command.Command;
import org.bukkit.command.CommandMap;
import org.bukkit.event.Event;
import org.bukkit.event.HandlerList;
import org.bukkit.help.HelpMap;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.PluginDescriptionFile;
import org.bukkit.plugin.PluginManager;

/**
 * What Paper calls as it starts and doesn't offer to plugins. All of it is looked up before a request
 * changes anything, so a server that lacks a part takes no request ({@link #find}), and no step is ever
 * left out.
 */
final class Internals {
    final Server bukkit = Bukkit.getServer();

    private final PluginManager plugins;
    private final Executor server;
    private final Method enablePlugin;
    private final Method syncCommands;
    private final Method initializeGeneralTopics;
    private final Method initializeCommands;
    private final Method setFallbackCommands;
    private final Method registerServerAliases;
    private final Object paperCommands;
    private final Method setValid;
    private final Method getDispatcherInternal;
    private final Method getServersDispatcher;
    private final Class<?> nodeCommand;
    private final Object lifecycle;
    private final Method callEvent;
    private final Object commandsEvent;
    private final Constructor<?> newCommandsEvent;
    private final Object initial;
    private final Field watchdogHasStarted;
    private final Method watchdogTick;

    /** Whether a start registers the aliases before Brigadier's commands: Paper up to 1.21.4 did. */
    final boolean aliasesComeFirst;
    /** Null on a Paper from before the event, 1.21.4 for one. */
    private final Constructor<?> newRegionsInitEvent;

    /** Who takes part in making new land. */
    final List<HandlerList> generation;
    /** Who hears of new land, and of what appears there. */
    final List<HandlerList> newLand;

    static Internals find() throws Unable {
        try {
            return new Internals();
        } catch (ReflectiveOperationException | LinkageError e) {
            throw new Unable("this server (" + Bukkit.getVersion() + ") takes no plugins once it runs: " + e);
        }
    }

    private Internals() throws ReflectiveOperationException {
        server = (Executor) type("net.minecraft.server.MinecraftServer").getMethod("getServer").invoke(null);

        plugins = (PluginManager) type("io.papermc.paper.plugin.manager.PaperPluginManagerImpl")
                .getMethod("getInstance")
                .invoke(null);
        enablePlugin = bukkit.getClass().getDeclaredMethod("enablePlugin", Plugin.class);
        enablePlugin.setAccessible(true);
        syncCommands = bukkit.getClass().getMethod("syncCommands");
        Class<?> help = bukkit.getHelpMap().getClass();
        initializeGeneralTopics = help.getMethod("initializeGeneralTopics");
        initializeCommands = help.getMethod("initializeCommands");
        Class<?> commands = bukkit.getCommandMap().getClass();
        setFallbackCommands = commands.getMethod("setFallbackCommands");
        registerServerAliases = commands.getMethod("registerServerAliases");

        Class<?> brigadier = type("io.papermc.paper.command.brigadier.PaperCommands");
        paperCommands = brigadier.getField("INSTANCE").get(null);
        setValid = brigadier.getMethod("setValid");
        getDispatcherInternal = brigadier.getMethod("getDispatcherInternal");
        getServersDispatcher = type("io.papermc.paper.command.brigadier.ApiMirrorRootNode").getMethod("getDispatcher");
        nodeCommand = type("org.bukkit.craftbukkit.command.VanillaCommandWrapper");
        String events = "io.papermc.paper.plugin.lifecycle.event.";
        Class<?> runner = type(events + "LifecycleEventRunner");
        lifecycle = runner.getField("INSTANCE").get(null);
        callEvent = runner.getMethod(
                "callEvent",
                type(events + "types.LifecycleEventType"),
                type(events + "PaperLifecycleEvent"),
                Predicate.class);
        commandsEvent = type(events + "types.LifecycleEvents").getField("COMMANDS").get(null);
        Class<?> cause = type(events + "registrar.ReloadableRegistrarEvent$Cause");
        initial = cause.getField("INITIAL").get(null);
        newCommandsEvent = type(events + "registrar.RegistrarEventImpl$ReloadableImpl")
                .getConstructor(type(events + "registrar.PaperRegistrar"), Class.class, cause);

        Class<?> watchdog = type("org.spigotmc.WatchdogThread");
        watchdogHasStarted = watchdog.getField("hasStarted");
        watchdogTick = watchdog.getMethod("tick");

        // The versions with that order have this method, which does nothing any more. The later lack it.
        aliasesComeFirst = Arrays.stream(bukkit.getClass().getDeclaredMethods())
                .anyMatch(m -> m.getName().equals("setVanillaCommands"));
        newRegionsInitEvent = regionsInitEvent();
        generation = handlers(
                "org.bukkit.event.world.ChunkPopulateEvent",
                "org.bukkit.event.world.AsyncStructureGenerateEvent",
                "org.bukkit.event.world.AsyncStructureSpawnEvent");
        newLand = handlers(
                "org.bukkit.event.world.ChunkLoadEvent",
                "org.bukkit.event.entity.EntitySpawnEvent",
                "com.destroystokyo.paper.event.entity.PreCreatureSpawnEvent");
    }

    private static List<HandlerList> handlers(String... events) throws ReflectiveOperationException {
        List<HandlerList> lists = new ArrayList<>();
        for (String event : events) {
            lists.add((HandlerList) type(event).getMethod("getHandlerList").invoke(null));
        }
        return lists;
    }

    private static Constructor<?> regionsInitEvent() throws ReflectiveOperationException {
        Class<?> event;
        try {
            event = type("io.papermc.paper.threadedregions.RegionizedServerInitEvent");
        } catch (ClassNotFoundException e) {
            return null;
        }
        return event.getConstructor();
    }

    private static Class<?> type(String name) throws ClassNotFoundException {
        return Class.forName(name, true, Internals.class.getClassLoader());
    }

    /** Something that only the server's thread may do. */
    interface Work {
        void run() throws Exception;
    }

    /** Has the server's thread do {@code work} between two ticks, and throws what it throws. */
    void onItsThread(Work work) throws Throwable {
        FutureTask<Void> task = new FutureTask<>(() -> {
            // A server that has stopped runs its tasks on whatever thread hands them in.
            if (!Bukkit.isPrimaryThread()) throw new IllegalStateException("the server has stopped");
            work.run();
            return null;
        });
        server.execute(task);
        try {
            task.get();
        } catch (ExecutionException e) {
            throw e.getCause();
        }
    }

    /**
     * Constructs the plugins of {@code jars}, then calls each one's {@code onLoad}, in the order that
     * their dependencies ask for. (The manager Bukkit has for everybody has the method too, but no
     * loader any more: there it does nothing.)
     */
    void load(File[] jars) {
        plugins.loadPlugins(jars);
    }

    /** Registers the plugin's permissions, then its commands, and enables it. */
    void enable(Plugin plugin) throws Exception {
        call(enablePlugin, bukkit, plugin);
    }

    /** Sends every player the commands there are now. */
    void syncCommands() throws Exception {
        call(syncCommands, bukkit);
    }

    /** Has the topics of {@code help.yml} in {@code /help}. */
    void initializeGeneralTopics(HelpMap help) throws Exception {
        call(initializeGeneralTopics, help);
    }

    /** Gives each command without a topic one. */
    void initializeCommands(HelpMap help) throws Exception {
        call(initializeCommands, help);
    }

    /** Registers Bukkit's {@code /help}, where no plugin has one. */
    void setFallbackCommands(CommandMap commands) throws Exception {
        call(setFallbackCommands, commands);
    }

    /** Registers the aliases of {@code commands.yml}. */
    void registerServerAliases(CommandMap commands) throws Exception {
        call(registerServerAliases, commands);
    }

    /** Has the plugins that {@code of} takes register their Brigadier commands. */
    void collectCommands(Predicate<Object> of) throws Exception {
        call(setValid, paperCommands);
        Object event = newCommandsEvent.newInstance(paperCommands, Plugin.class, initial);
        call(callEvent, lifecycle, commandsEvent, event, of);
    }

    /** The commands as Bukkit's map has them, by label. */
    CommandNode<?> registeredCommands() throws ReflectiveOperationException {
        return ((CommandDispatcher<?>) getDispatcherInternal.invoke(paperCommands)).getRoot();
    }

    /** The commands as the server runs them, by label. */
    CommandNode<?> runCommands() throws ReflectiveOperationException {
        return ((CommandDispatcher<?>) getServersDispatcher.invoke(registeredCommands())).getRoot();
    }

    /** Whether {@code c} only stands for a node, one of Minecraft's or of a plugin's. */
    boolean isNode(Command c) {
        return nodeCommand.isInstance(c);
    }

    /**
     * The last event of a start, after {@code ServerLoadEvent}; null where there is none. Every newer
     * Paper has it, not only Folia.
     */
    Event newRegionsInitEvent() throws ReflectiveOperationException {
        return newRegionsInitEvent == null ? null : (Event) newRegionsInitEvent.newInstance();
    }

    /**
     * Whether the watchdog minds a long tick. It doesn't while a server starts, whose plugins may take
     * their time; else it logs a thread dump after 10 s and ends the server after 60.
     */
    void watchdog(boolean on) throws Exception {
        call(watchdogTick, null);
        watchdogHasStarted.setBoolean(null, on);
    }

    /** Whether Paper passes the plugin over, having its own. */
    static boolean isBundled(PluginDescriptionFile plugin) {
        return plugin.getMain().equals("me.lucko.spark.bukkit.BukkitSparkPlugin") && hasOwnSpark();
    }

    /** Whether it is Paper's own spark that runs, and no plugin. */
    static boolean hasOwnSpark() {
        try {
            return !(boolean) type("io.papermc.paper.SparksFly").getMethod("isPluginPreferred").invoke(null);
        } catch (ReflectiveOperationException e) {
            return false; // A Paper that has none.
        }
    }

    private static void call(Method method, Object on, Object... with) throws Exception {
        try {
            method.invoke(on, with);
        } catch (InvocationTargetException e) {
            if (e.getCause() instanceof Exception cause) throw cause;
            throw e;
        }
    }
}
