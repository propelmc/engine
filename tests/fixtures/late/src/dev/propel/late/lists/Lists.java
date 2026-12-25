package dev.propel.late.lists;

import dev.propel.late.Late;
import io.papermc.paper.threadedregions.scheduler.ScheduledTask;
import java.io.IOException;
import java.io.PrintWriter;
import java.lang.reflect.Field;
import java.lang.reflect.Method;
import java.lang.reflect.Modifier;
import java.nio.file.Files;
import java.nio.file.Path;
import java.security.MessageDigest;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.Collection;
import java.util.HexFormat;
import java.util.IdentityHashMap;
import java.util.List;
import java.util.Map;
import java.util.TreeMap;
import java.util.jar.JarFile;
import java.util.stream.Collectors;
import java.util.stream.Stream;
import org.bukkit.Bukkit;
import org.bukkit.Keyed;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.PluginIdentifiableCommand;
import org.bukkit.event.Event;
import org.bukkit.event.EventHandler;
import org.bukkit.event.HandlerList;
import org.bukkit.permissions.Permission;
import org.bukkit.plugin.Plugin;
import org.bukkit.plugin.RegisteredListener;
import org.bukkit.plugin.RegisteredServiceProvider;
import org.bukkit.scheduler.BukkitTask;

/**
 * Writes down what is registered in its server, for layers.py to compare. A line is a kind, a name and what there
 * is to say of that, with tabs between. The handlers of an event are in the order in which they run, and the
 * providers of a service in that in which they are taken. The order of all others says nothing.
 */
public final class Lists extends Late {
    /** Of a class made as the server runs: another one in each. */
    private static final String MADE = "(\\$\\$Lambda|\\$Proxy|GeneratedMethodAccessor).*";

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        try (PrintWriter out = new PrintWriter(Files.newBufferedWriter(Path.of(args[0])))) {
            plugins(out);
            events(out);
            commands(out);
            permissions(out);
            services(out);
            recipes(out);
            files(out);
        } catch (Exception e) {
            throw new IllegalStateException(e);
        }
        say("listed");
        return true;
    }

    private static void line(PrintWriter out, String... fields) {
        out.println(Stream.of(fields).map(f -> f.replaceAll("\\p{Cntrl}+", " ")).collect(Collectors.joining("\t")));
    }

    private static String name(Class<?> c) {
        return c.getName().replaceAll(MADE, "$1");
    }

    private Plugin[] all() {
        return getServer().getPluginManager().getPlugins();
    }

    private void plugins(PrintWriter out) {
        List<BukkitTask> tasks = getServer().getScheduler().getPendingTasks();
        List<ScheduledTask> regions = pending(getServer().getGlobalRegionScheduler());
        List<ScheduledTask> aside = pending(getServer().getAsyncScheduler());
        var channels = getServer().getMessenger();
        for (Plugin p : all()) {
            line(out, "plugin", p.getName(), p.getPluginMeta().getVersion() + (p.isEnabled() ? "" : " off"));
            Map<String, Integer> kinds = new TreeMap<>();
            for (BukkitTask t : tasks) if (t.getOwner() == p) kinds.merge(kind(t), 1, Integer::sum);
            for (ScheduledTask t : regions) if (t.getOwningPlugin() == p) kinds.merge("global" + again(t), 1, Integer::sum);
            for (ScheduledTask t : aside) if (t.getOwningPlugin() == p) kinds.merge("async" + again(t), 1, Integer::sum);
            kinds.forEach((kind, n) -> line(out, "task", p.getName() + " " + kind, "" + n));
            for (String c : channels.getIncomingChannels(p)) line(out, "channel", p.getName() + " from " + c, "");
            for (String c : channels.getOutgoingChannels(p)) line(out, "channel", p.getName() + " to " + c, "");
        }
    }

    private static String kind(BukkitTask t) {
        try {
            Method period = Stream.<Class<?>>iterate(t.getClass(), c -> c != null, Class::getSuperclass)
                    .flatMap(c -> Arrays.stream(c.getDeclaredMethods()))
                    .filter(m -> m.getName().equals("getPeriod"))
                    .findFirst()
                    .orElseThrow();
            period.setAccessible(true);
            long every = (Long) period.invoke(t);
            return (t.isSync() ? "on the server's thread" : "aside") + (every > 0 ? ", each " + every + " ticks" : ", once");
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException(e);
        }
    }

    private static String again(ScheduledTask t) {
        return t.isRepeatingTask() ? ", again and again" : ", once";
    }

    /** Those of a scheduler that Paper's API has no list of: what its fields hold. */
    private static List<ScheduledTask> pending(Object scheduler) {
        List<ScheduledTask> all = new ArrayList<>();
        try {
            for (Field f : scheduler.getClass().getDeclaredFields()) {
                if (Modifier.isStatic(f.getModifiers())) continue;
                f.setAccessible(true);
                Object held = f.get(scheduler);
                if (held instanceof Map<?, ?> m) held = new ArrayList<>(m.values());
                if (held instanceof Collection<?> c) add(all, c);
            }
        } catch (ReflectiveOperationException e) {
            throw new IllegalStateException(e);
        }
        return all;
    }

    private static void add(List<ScheduledTask> all, Collection<?> held) {
        for (Object o : held) {
            if (o instanceof Collection<?> more) add(all, more);
            else if (o instanceof ScheduledTask t) all.add(t);
        }
    }

    private void events(PrintWriter out) throws IOException {
        Map<HandlerList, String> names = new IdentityHashMap<>();
        // Those of Paper's API, and those that a plugin has itself.
        try (JarFile api = new JarFile(Path.of(Event.class.getProtectionDomain().getCodeSource().getLocation().getPath()).toFile())) {
            api.stream()
                    .map(e -> e.getName())
                    .filter(n -> n.endsWith("Event.class"))
                    .forEach(n -> known(names, n.substring(0, n.length() - 6).replace('/', '.')));
        }
        for (RegisteredListener l : HandlerList.getHandlerLists().stream()
                .flatMap(h -> Arrays.stream(h.getRegisteredListeners()))
                .toList()) {
            for (Class<?> c = l.getListener().getClass(); c != null; c = c.getSuperclass()) {
                Method[] methods;
                try {
                    methods = c.getDeclaredMethods();
                } catch (NoClassDefFoundError e) {
                    continue; // It names a class of a plugin that isn't there.
                }
                for (Method m : methods) {
                    if (m.isAnnotationPresent(EventHandler.class)) known(names, m.getParameterTypes()[0]);
                }
            }
        }
        for (HandlerList list : HandlerList.getHandlerLists()) {
            for (RegisteredListener l : list.getRegisteredListeners()) {
                String event = names.getOrDefault(list, "one that nobody names, of " + l.getPlugin().getName());
                String how = l.getPriority() + (l.isIgnoringCancelled() ? " ignores cancelled" : "");
                line(out, "event", event, how, l.getPlugin().getName(), name(l.getListener().getClass()));
            }
        }
    }

    private static void known(Map<HandlerList, String> names, String event) {
        try {
            known(names, Class.forName(event, false, Event.class.getClassLoader()));
        } catch (ClassNotFoundException e) {
            throw new IllegalStateException(e);
        }
    }

    /** The list that {@code event} is in is that of the class that has the method for it. */
    private static void known(Map<HandlerList, String> names, Class<?> event) {
        for (Class<?> c = event; c != null && c != Event.class; c = c.getSuperclass()) {
            try {
                Method m = c.getDeclaredMethod("getHandlerList");
                if (!Modifier.isStatic(m.getModifiers())) return;
                m.setAccessible(true);
                names.put((HandlerList) m.invoke(null), c.getName());
                return;
            } catch (NoSuchMethodException e) {
                // The class above has it.
            } catch (ReflectiveOperationException e) {
                throw new IllegalStateException(e);
            }
        }
    }

    private void commands(PrintWriter out) {
        Map<String, Command> known = getServer().getCommandMap().getKnownCommands();
        // The iterator of Paper's own map has the commands' names alone.
        for (String label : known.keySet().stream().toList()) {
            Command c = known.get(label);
            if (c == null) continue;
            line(out, "command", label, whose(c), c.getName());
        }
    }

    private String whose(Command c) {
        if (c instanceof PluginIdentifiableCommand of && of.getPlugin() != null) return of.getPlugin().getName();
        for (Plugin p : all()) if (p.getClass().getClassLoader() == c.getClass().getClassLoader()) return p.getName();
        return "the server's " + c.getClass().getSimpleName();
    }

    private void permissions(PrintWriter out) {
        for (Permission p : getServer().getPluginManager().getPermissions()) {
            line(out, "permission", p.getName(), p.getDefault() + " " + new TreeMap<>(p.getChildren()));
        }
    }

    private void services(PrintWriter out) {
        var services = getServer().getServicesManager();
        for (Class<?> service : services.getKnownServices()) {
            Collection<? extends RegisteredServiceProvider<?>> all = services.getRegistrations(service);
            for (RegisteredServiceProvider<?> r : all) {
                String by = name(r.getProvider().getClass());
                line(out, "service", service.getName(), r.getPriority().name(), r.getPlugin().getName(), by);
            }
        }
    }

    private static void recipes(PrintWriter out) {
        Bukkit.recipeIterator().forEachRemaining(r -> {
            String key = r instanceof Keyed k ? k.getKey().toString() : "one without a key";
            if (!key.startsWith("minecraft:")) line(out, "recipe", key, r.getResult().toString());
        });
    }

    private void files(PrintWriter out) throws Exception {
        Path plugins = getServer().getPluginsFolder().toPath();
        try (Stream<Path> files = Files.walk(plugins)) {
            for (Path f : files.filter(Files::isRegularFile).toList()) {
                byte[] digest = MessageDigest.getInstance("SHA-256").digest(Files.readAllBytes(f));
                line(out, "file", plugins.relativize(f).toString(), HexFormat.of().formatHex(digest, 0, 8));
            }
        }
    }
}
