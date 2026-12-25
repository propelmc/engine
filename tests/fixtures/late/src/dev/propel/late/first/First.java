package dev.propel.late.first;

import com.mojang.brigadier.arguments.StringArgumentType;
import dev.propel.late.Late;
import io.papermc.paper.command.brigadier.Commands;
import io.papermc.paper.plugin.lifecycle.event.types.LifecycleEvents;
import io.papermc.paper.threadedregions.RegionizedServerInitEvent;
import java.util.List;
import org.bukkit.event.EventHandler;
import org.bukkit.event.Listener;
import org.bukkit.event.server.ServerLoadEvent;
import org.bukkit.event.world.WorldInitEvent;
import org.bukkit.event.world.WorldLoadEvent;

/** With {@code load: STARTUP}, and a command that only Paper's lifecycle event registers. */
public final class First extends Late {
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

    private record Regions(First plugin) implements Listener {
        @EventHandler
        public void on(RegionizedServerInitEvent e) {
            plugin.say("regions are there");
        }
    }
}
