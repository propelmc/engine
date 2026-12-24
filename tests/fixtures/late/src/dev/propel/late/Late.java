package dev.propel.late;

import com.mojang.brigadier.arguments.StringArgumentType;
import io.papermc.paper.command.brigadier.Commands;
import io.papermc.paper.plugin.lifecycle.event.types.LifecycleEvents;
import io.papermc.paper.threadedregions.RegionizedServerInitEvent;
import java.util.List;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.event.EventHandler;
import org.bukkit.event.Listener;
import org.bukkit.event.server.ServerLoadEvent;
import org.bukkit.event.world.ChunkLoadEvent;
import org.bukkit.event.world.WorldInitEvent;
import org.bukkit.event.world.WorldLoadEvent;
import org.bukkit.generator.BlockPopulator;
import org.bukkit.plugin.ServicePriority;
import org.bukkit.plugin.java.JavaPlugin;

/** The plugins of this fixture. Each logs what happens to it, for late.py and layers.py in tests/it to find. */
public abstract class Late extends JavaPlugin implements Listener {
    void say(String what) {
        getLogger().info(what);
    }

    /** With {@code load: STARTUP}, and a command that only Paper's lifecycle event registers. */
    public static final class First extends Late {
        @Override
        public void onEnable() {
            getServer().getPluginManager().registerEvents(this, this);
            try {
                Class.forName("io.papermc.paper.threadedregions.RegionizedServerInitEvent");
                getServer().getPluginManager().registerEvents(new Regions(this), this);
            } catch (ClassNotFoundException e) {
                // A Paper from before the event.
            }
            getServer().getScheduler().runTask(this, () -> say("a tick later"));
            getLifecycleManager().registerEventHandler(LifecycleEvents.COMMANDS, e -> e.registrar().register(
                Commands.literal("brig")
                    .then(Commands.argument("what", StringArgumentType.word())
                        .suggests((c, b) -> b.suggest("red").suggest("blue").buildFuture())
                        .executes(c -> {
                            say("brig " + StringArgumentType.getString(c, "what"));
                            return 1;
                        }))
                    .build(),
                "a Brigadier command", List.of("br")));
        }

        @EventHandler
        public void on(WorldInitEvent e) {
            say("init of " + e.getWorld().getName());
        }

        @EventHandler
        public void on(WorldLoadEvent e) {
            say("load of " + e.getWorld().getName());
        }

        @EventHandler
        public void on(ServerLoadEvent e) {
            say("server load " + e.getType());
        }
    }

    private record Regions(First plugin) implements Listener {
        @EventHandler
        public void on(RegionizedServerInitEvent e) {
            plugin.say("regions are there");
        }
    }

    /** Needs First. Its commands are in its {@code plugin.yml}, one of them the server's own {@code /help}. */
    public static final class Second extends Late {
        @Override
        public void onEnable() {
            getLogger().severe("no database, going on without");
        }

        @Override
        public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
            if (!String.join(" ", args).equals("check")) {
                say(label + " " + String.join(" ", args));
                return true;
            }
            var map = getServer().getCommandMap();
            var plugins = getServer().getPluginManager();
            say("tab " + map.tabComplete(sender, "second "));
            say("tab of brig " + map.tabComplete(sender, "brig "));
            say("permission " + plugins.getPermission("second.use").getDefault());
            say("topics " + (getServer().getHelpMap().getHelpTopic("/second") != null)
                + " " + (getServer().getHelpMap().getHelpTopic("Second") != null));
            say("aliases " + map.getKnownCommands().get("tele").getClass().getSimpleName()
                + " " + map.getKnownCommands().get("tp").getClass().getSimpleName());
            say("after First " + plugins.isPluginEnabled("First"));
            return true;
        }

        @Override
        public List<String> onTabComplete(CommandSender sender, Command command, String label, String[] args) {
            return List.of("one", "two");
        }
    }

    /** The one that somebody works on: says which version of it runs, and with which config. */
    public static final class Mine extends Late {
        @Override
        public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
            say("version " + getPluginMeta().getVersion() + ", " + getConfig().getString("greeting", "no greeting"));
            return true;
        }
    }

    /** Wants to see the server start. */
    public static final class Starts extends Late {
        @Override
        public void onEnable() {
            if (getServer().getCurrentTick() > 0) {
                throw new IllegalStateException("too late");
            }
            say("in time");
        }
    }

    /** Turns itself off if Mine isn't there, which its {@code plugin.yml} doesn't say. */
    public static final class Leans extends Late {
        @Override
        public void onEnable() {
            if (getServer().getPluginManager().getPlugin("Mine") == null) {
                getLogger().warning("off without Mine");
                getServer().getPluginManager().disablePlugin(this);
            }
        }

        @Override
        public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
            say("leans on Mine");
            return true;
        }
    }

    /** Adds something to new land, and wants to know of it. */
    public static final class Plants extends Late {
        @Override
        public void onEnable() {
            getServer().getWorlds().getFirst().getPopulators().add(new BlockPopulator() {});
            getServer().getPluginManager().registerEvents(this, this);
        }

        @EventHandler
        public void on(ChunkLoadEvent e) {
        }
    }

    /** Offers a service whose class isn't its own, as an economy plugin does for Vault. */
    public static final class Offers extends Late {
        @Override
        public void onEnable() {
            getServer().getServicesManager().register(Runnable.class, () -> { }, this, ServicePriority.Normal);
        }
    }

    /** Enables, and fails as Paper asks it for its commands. */
    public static final class Breaks extends Late {
        @Override
        public void onEnable() {
            getLifecycleManager().registerEventHandler(LifecycleEvents.COMMANDS, e -> {
                throw new IllegalStateException("no commands today");
            });
        }
    }

    /** Takes the server with it. */
    public static final class Halts extends Late {
        @Override
        public void onEnable() {
            say("that was it");
            Runtime.getRuntime().halt(7);
        }
    }

    /** Never done. */
    public static final class Hangs extends Late {
        @Override
        public void onEnable() {
            while (true) {
                try {
                    Thread.sleep(60_000);
                } catch (InterruptedException e) {
                    say("not now");
                }
            }
        }
    }
}
