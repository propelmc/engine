package dev.propel.late.hunts;

import dev.propel.late.Late;
import org.bukkit.event.EventHandler;
import org.bukkit.event.entity.CreatureSpawnEvent;

/** Wants to know of every creature. */
public final class Hunts extends Late {
    @Override
    public void onEnable() {
        getServer().getPluginManager().registerEvents(this, this);
    }

    @EventHandler
    public void on(CreatureSpawnEvent e) {
    }
}
