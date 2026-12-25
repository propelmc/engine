package dev.propel.late.plants;

import dev.propel.late.Late;
import org.bukkit.event.EventHandler;
import org.bukkit.event.world.ChunkLoadEvent;
import org.bukkit.generator.BlockPopulator;

/** Adds something to new land, and wants to know of it. */
public final class Plants extends Late {
    @Override
    public void onEnable() {
        getServer().getWorlds().getFirst().getPopulators().add(new BlockPopulator() {});
        getServer().getPluginManager().registerEvents(this, this);
    }

    @EventHandler
    public void on(ChunkLoadEvent e) {
    }
}
