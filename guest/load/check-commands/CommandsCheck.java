package dev.propel.load;

import com.mojang.brigadier.CommandDispatcher;
import com.mojang.brigadier.arguments.StringArgumentType;
import com.mojang.brigadier.builder.LiteralArgumentBuilder;
import com.mojang.brigadier.tree.LiteralCommandNode;
import io.papermc.paper.command.brigadier.ApiMirrorRootNode;
import io.papermc.paper.command.brigadier.PaperCommands;
import io.papermc.paper.plugin.configuration.PluginMeta;
import java.io.StringReader;
import java.lang.reflect.Field;
import java.lang.reflect.Proxy;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.file.Path;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Map;
import java.util.Set;
import java.util.function.BiFunction;
import java.util.logging.Logger;
import java.util.stream.Collectors;
import net.minecraft.commands.CommandSourceStack;
import net.minecraft.commands.synchronization.ArgumentTypeInfo;
import net.minecraft.commands.synchronization.ArgumentTypeInfos;
import org.bukkit.Bukkit;
import org.bukkit.Server;
import org.bukkit.command.Command;
import org.bukkit.command.PluginCommand;
import org.bukkit.command.PluginCommandYamlParser;
import org.bukkit.command.defaults.VersionCommand;
import org.bukkit.craftbukkit.command.CraftCommandMap;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.PluginDescriptionFile;
import org.bukkit.plugin.PluginManager;

/**
 * What {@link Commands} says of a server whose plugins register, replace and remove commands in many ways, without
 * that server: Paper's own command map and dispatchers are real, the plugins only have a name, a {@code plugin.yml}
 * and a class loader. {@code check.sh} runs it.
 *
 * <p>In each case Base is in the server first. After {@link #loaded} come the late ones, as in a layered build; a case
 * without it is a start. {@link #says} has the lines that the agent answers, with | for a tab.
 */
final class CommandsCheck {
    private static URL classes;
    private static final List<Plugin> plugins = new ArrayList<>();
    private static final Set<String> off = new HashSet<>();
    private static CommandDispatcher<CommandSourceStack> dispatcher;
    private static Internals server;
    private static CraftCommandMap commands;
    /** What there was before the late plugins came, or null at a start. */
    private static Map<String, Map.Entry<String, List<Object>>> before;

    private static int cases;
    private static int wrong;

    private CommandsCheck() {}

    /** One that calls itself {@code plugin}, with classes of its own. */
    private record Mod(Plugin plugin, Class<?> plain, Class<?> owned, Class<?> runs) {
        Command plain(String name, String... aliases) throws Exception {
            return (Command) plain.getConstructors()[0].newInstance(name, List.of(aliases));
        }

        /** A command that says whose it is. */
        Command owned(String name, String... aliases) throws Exception {
            return ofItsClass(plugin, name, aliases);
        }

        /** One of this plugin's class that says that it is {@code whose}. */
        Command ofItsClass(Plugin whose, String name, String... aliases) throws Exception {
            return (Command) owned.getConstructors()[0].newInstance(whose, name, List.of(aliases));
        }

        /** As every plugin does by {@code getCommandMap()}. */
        void registers(Command c) {
            commands.register(prefix(), c);
        }

        /** As Bukkit does for the {@code plugin.yml} when it enables the plugin. */
        void registersWhatItDeclares() {
            commands.registerAll(prefix(), PluginCommandYamlParser.parse(plugin));
        }

        /** One of Bukkit's own class, which plugins make by reflection for what isn't in their {@code plugin.yml}. */
        Command ofBukkits(String name) throws Exception {
            var constructor = PluginCommand.class.getDeclaredConstructor(String.class, Plugin.class);
            constructor.setAccessible(true);
            return constructor.newInstance(name, plugin);
        }

        /** In Paper's lifecycle event. */
        void registersInTheEvent(String label, String... aliases) throws Exception {
            PluginMeta meta = proxy(PluginMeta.class, (m, a) -> switch (m) {
                case "getName" -> plugin.getName();
                case "namespace" -> prefix();
                default -> null;
            });
            PaperCommands.INSTANCE.registerWithFlagsInternal(
                    meta, prefix(), plugin.getName(), node(label), "", List.of(aliases), Set.of());
        }

        /** Its own nodes on the server's dispatcher, past Bukkit. */
        void addsNodes(String... labels) throws Exception {
            for (String label : labels) dispatcher.getRoot().addChild(node(label));
        }

        @SuppressWarnings("unchecked")
        private <S> LiteralCommandNode<S> node(String label) throws Exception {
            var run = (com.mojang.brigadier.Command<S>) runs.getConstructors()[0].newInstance();
            var sub = LiteralArgumentBuilder.<S>literal("sub").executes(run);
            return LiteralArgumentBuilder.<S>literal(label).executes(run).then(sub).build();
        }

        private String prefix() {
            return plugin.getName().toLowerCase(Locale.ROOT);
        }
    }

    /** One whose methods answer what {@code answers} has for their names and arguments, or as good as nothing. */
    private static <T> T proxy(Class<T> type, BiFunction<String, Object[], Object> answers) {
        return proxy(type.getClassLoader(), type, answers);
    }

    private static <T> T proxy(ClassLoader own, Class<T> type, BiFunction<String, Object[], Object> answers) {
        return type.cast(Proxy.newProxyInstance(own, new Class<?>[] {type}, (self, m, args) -> {
            Object answer = m.getName().equals("equals") ? (Object) (self == args[0]) : answers.apply(m.getName(), args);
            if (answer != null) return answer;
            Class<?> back = m.getReturnType();
            return back == boolean.class ? (Object) false : back == int.class ? 0 : back == String.class ? "" : null;
        }));
    }

    /** A plugin that has these commands in its {@code plugin.yml}, by name or with what it says of them. */
    private static Mod plugin(String name, String... declared) throws Exception {
        String list = Arrays.stream(declared)
                .map(c -> c.endsWith("}") ? c : c + ": {}")
                .collect(Collectors.joining(", "));
        String yml = "{name: " + name + ", version: '1', main: a.B, commands: {" + list + "}}";
        PluginDescriptionFile description = new PluginDescriptionFile(new StringReader(yml));
        ClassLoader own = new URLClassLoader(new URL[] {classes}, CommandsCheck.class.getClassLoader());
        Plugin p = proxy(own, Plugin.class, (m, a) -> switch (m) {
            case "getName" -> name;
            case "getDescription" -> description;
            case "isEnabled" -> !off.contains(name);
            default -> null;
        });
        plugins.add(p);
        return new Mod(
                p,
                own.loadClass("OfAPlugin$Plain"),
                own.loadClass("OfAPlugin$Owned"),
                own.loadClass("OfAPlugin$Runs"));
    }

    private static void newServer() throws Exception {
        plugins.clear();
        off.clear();
        before = null;
        newDispatcher();
        PluginManager manager = proxy(PluginManager.class, (m, a) -> switch (m) {
            case "getPlugins" -> plugins.toArray(Plugin[]::new);
            case "getPlugin" -> plugins.stream().filter(p -> p.getName().equals(a[0])).findFirst().orElse(null);
            default -> null;
        });
        Server bukkit = proxy(Server.class, (m, a) -> switch (m) {
            case "getPluginManager" -> manager;
            case "getCommandMap" -> commands;
            case "getLogger" -> Logger.getAnonymousLogger();
            default -> null;
        });
        commands = new CraftCommandMap(bukkit);
        field(Bukkit.class, "server").set(null, bukkit);
        server = new Internals(bukkit);
    }

    private static void newDispatcher() throws Exception {
        CommandDispatcher<CommandSourceStack> its = dispatcher = new CommandDispatcher<>();
        ApiMirrorRootNode root = new ApiMirrorRootNode() {
            @Override
            public CommandDispatcher<CommandSourceStack> getDispatcher() {
                return its;
            }
        };
        field(PaperCommands.class, "dispatcher").set(PaperCommands.INSTANCE, new CommandDispatcher<>(root));
    }

    private static Field field(Class<?> type, String name) throws Exception {
        Field f = type.getDeclaredField(name);
        f.setAccessible(true);
        return f;
    }

    private static void loaded() throws Exception {
        before = new Commands(server).ofPlugins();
    }

    private static void removes(String... labels) {
        for (String label : labels) commands.getKnownCommands().remove(label);
    }

    private static void puts(Command c, String... labels) {
        for (String label : labels) commands.getKnownCommands().put(label, c);
    }

    private static void says(String... lines) throws Exception {
        Commands now = new Commands(server);
        now.compare(before);
        same(lines, now);
    }

    private static void same(String[] lines, Commands now) {
        StringBuilder said = new StringBuilder(now.shared());
        now.unlike().forEach((what, whose) -> said.append(Answer.unlike(what, whose)));
        String expected = Arrays.stream(lines).map(l -> l + "\n").collect(Collectors.joining());
        if (said.toString().replace('\t', '|').equals(expected)) return;
        wrong++;
        String at = StackWalker.getInstance().walk(all -> all.filter(f -> f.getMethodName().startsWith("lambda"))
                .findFirst().map(f -> "line " + f.getLineNumber()).orElse("?"));
        System.out.print(at + ": says\n" + said.toString().replace('\t', '|') + "and not\n" + expected);
    }

    private interface Case {
        void run() throws Exception;
    }

    private static void check(Case one) throws Exception {
        cases++;
        newServer();
        one.run();
    }

    @SuppressWarnings("unchecked")
    public static void main(String[] args) throws Exception {
        classes = Path.of(args[0]).toUri().toURL();
        // Else Paper asks for the registries of a server that has started.
        var types = (Map<Class<?>, Object>) field(ArgumentTypeInfos.class, "BY_CLASS").get(null);
        types.put(StringArgumentType.class, proxy(ArgumentTypeInfo.class, (m, a) -> null));

        bukkits();
        events();
        nodes();
        replaced();
        again();
        gone();

        System.out.println(cases + " cases, " + wrong + " wrong");
        // Paper's classes have threads of their own.
        System.exit(wrong == 0 ? 0 : 1);
    }

    /** Commands that both register as Bukkit does: a command's own name goes before an alias, else the first stays. */
    private static void bukkits() throws Exception {
        check(() -> {
            Mod base = plugin("Base");
            base.registers(base.owned("x"));
            loaded();
            Mod late = plugin("Late");
            late.registers(late.owned("x"));
            says("shared|x|Base|registered Base|registered Late");
        });
        check(() -> {
            Mod base = plugin("Base");
            base.registers(base.plain("x"));
            loaded();
            Mod late = plugin("Late");
            late.registers(late.plain("y", "x"));
            says("shared|x|Base|registered Base|registered-alias Late");
        });
        check(() -> {
            Mod base = plugin("Base");
            base.registers(base.plain("y", "x"));
            loaded();
            Mod late = plugin("Late");
            late.registers(late.plain("x"));
            says("shared|x|Late|registered-alias Base|registered Late");
        });
        // The same, of the plugin.yml.
        check(() -> {
            plugin("Base", "x").registersWhatItDeclares();
            loaded();
            plugin("Late", "x").registersWhatItDeclares();
            says("shared|x|Base|declared Base|declared Late");
        });
        check(() -> {
            plugin("Base", "y: {aliases: [x]}").registersWhatItDeclares();
            loaded();
            Mod late = plugin("Late");
            late.registers(late.ofBukkits("x"));
            says("shared|x|Late|declared-alias Base|registered Late");
        });
        // One plugin alone shares nothing with itself, in whichever order.
        for (boolean isAliasFirst : new boolean[] {true, false}) {
            check(() -> {
                plugin("Base");
                loaded();
                Mod late = plugin("Late");
                if (isAliasFirst) late.registers(late.plain("a", "b"));
                late.registers(late.plain("b"));
                if (!isAliasFirst) late.registers(late.plain("a", "b"));
                says();
                before = null;
                says();
            });
        }
        // Only with its prefix, by itself.
        check(() -> {
            plugin("Base");
            loaded();
            puts(plugin("Late").plain("only"), "late:only");
            says("shared|only||put Late");
        });
    }

    /** Those of Paper's lifecycle event take the place of others, and among them the last one's does. */
    private static void events() throws Exception {
        String[][] all = {
            // How Base and Late register /x, and whose it is then.
            {"lifecycle", "lifecycle", "Late"},
            {"lifecycle", "lifecycle-alias", "Base"},
            {"lifecycle-alias", "lifecycle-alias", "Base"},
            {"lifecycle", "registered", "Late"},
            {"registered", "lifecycle", "Late"},
        };
        for (String[] of : all) {
            check(() -> {
                has(plugin("Base"), of[0]);
                loaded();
                has(plugin("Late"), of[1]);
                says("shared|x|" + of[2] + "|" + of[0] + " Base|" + of[1] + " Late");
            });
        }
    }

    private static void has(Mod mod, String how) throws Exception {
        switch (how) {
            case "lifecycle" -> mod.registersInTheEvent("x");
            case "lifecycle-alias" -> mod.registersInTheEvent("of-" + mod.prefix(), "x");
            default -> mod.registers(mod.owned("x"));
        }
    }

    /** One that adds nodes of its own to a command that it registers as well. */
    private static void nodes() throws Exception {
        check(() -> {
            plugin("Base");
            loaded();
            Mod late = plugin("Late");
            late.registers(late.owned("x"));
            late.addsNodes("x");
            says();
            late.addsNodes("late:x");
            says();
            before = null;
            says();
        });
    }

    /** Something else is where Base's command was, and Late didn't register it. */
    private static void replaced() throws Exception {
        String nothingTells = "nothing tells whose the command /x is, which Base registered";
        check(() -> {
            Mod base = plugin("Base");
            base.registers(base.owned("x"));
            loaded();
            puts(plugin("Late").plain("x"), "x");
            says("unlike|Late|" + nothingTells + "|Base");
            before = null;
            says("shared|x|?|registered Base");
        });
        // Of Base's class, but it says whose it is.
        check(() -> {
            Mod base = plugin("Base");
            base.registers(base.plain("x"));
            loaded();
            Command its = base.ofItsClass(plugin("Late").plugin(), "x");
            puts(its, "x");
            says("unlike|Late|" + nothingTells + "|Base");
            puts(its, "base:x");
            says(
                    "unlike|Late|Late took the command /base:x from Base|Base",
                    "unlike|Late|Late took the command /x from Base|Base");
        });
        // With a prefix that is no plugin's.
        check(() -> {
            commands.register("lib", plugin("Base").plain("x"));
            loaded();
            commands.register("lib", plugin("Late").plain("x"));
            says(
                    "unlike|Late|Late took the command /lib:x from Base|Base",
                    "unlike|Late|nothing tells whose the command /x is, which Late registered");
        });
        // One late plugin that takes another late one's: seen between the two alone.
        check(() -> {
            plugin("Base");
            loaded();
            Mod late = plugin("Late");
            late.registers(late.plain("x"));
            var between = new Commands(server).ofPlugins();
            puts(plugin("Last").plain("x"), "x", "late:x");
            Commands now = new Commands(server);
            now.takenSince(between);
            same(
                    new String[] {
                        "unlike|Last|Last took the command /late:x from Late|Late",
                        "unlike|Last|Last took the command /x from Late|Late"
                    },
                    now);
        });
    }

    /** Base registers its own command once more after the load, which takes nothing from anybody. */
    private static void again() throws Exception {
        for (boolean isOwned : new boolean[] {true, false}) {
            check(() -> {
                Mod base = plugin("Base");
                base.registers(isOwned ? base.owned("x") : base.plain("x"));
                loaded();
                plugin("Late");
                removes("x", "base:x");
                base.registers(isOwned ? base.owned("x") : base.plain("x"));
                says();
            });
        }
        check(() -> {
            Mod base = plugin("Base");
            base.addsNodes("x", "base:x");
            loaded();
            plugin("Late");
            base.addsNodes("x", "base:x");
            says();
        });
        // As all of the event's are after `minecraft:reload`.
        check(() -> {
            Mod base = plugin("Base");
            base.registersInTheEvent("x");
            loaded();
            plugin("Late");
            newDispatcher();
            base.registersInTheEvent("x");
            says();
        });
        // By a class that says nothing, but it is in the plugin.yml.
        check(() -> {
            plugin("Base", "x");
            loaded();
            plugin("Late");
            commands.register("base", new VersionCommand("x"));
            says();
        });
    }

    /** Somebody removes commands. */
    private static void gone() throws Exception {
        check(() -> {
            Mod base = plugin("Base");
            base.registers(base.plain("x"));
            loaded();
            plugin("Late");
            removes("x", "base:x");
            says(
                    "unlike||somebody took the command /base:x from Base|Base",
                    "unlike||somebody took the command /x from Base|Base");
        });
        // It is still there with its prefix, or in the plugin.yml.
        check(() -> {
            plugin("Base");
            Mod late = plugin("Late", "fly", "Run");
            late.registers(late.owned("fly"));
            removes("fly");
            says("shared|fly||registered Late", "shared|run||declared Late");
            removes("late:fly");
            says("shared|fly||declared Late", "shared|run||declared Late");
        });
        // Whoever removed it did so before the load: it stays, and nothing here shows that a start is otherwise.
        check(() -> {
            plugin("Base");
            loaded();
            Mod late = plugin("Late", "fly");
            late.registers(late.owned("fly"));
            says();
        });
        // What was gone before the load isn't the load's.
        check(() -> {
            plugin("Base", "fly");
            says("shared|fly||declared Base");
            loaded();
            Mod late = plugin("Late");
            late.registers(late.owned("other"));
            says();
        });
        // One that is off wants nothing, and Bukkit takes no name with a colon.
        check(() -> {
            off.add("Late");
            plugin("Base", "a:b");
            plugin("Late", "fly");
            says();
        });
    }
}
