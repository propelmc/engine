package dev.propel.late.drops;

import dev.propel.late.Late;
import org.bukkit.event.EventHandler;
import org.bukkit.event.entity.ItemSpawnEvent;

/** Wants to know of items alone, whose event is one of those by which creatures come too. */
public final class Drops extends Late {
    @Override
    public void onEnable() {
        getServer().getPluginManager().registerEvents(this, this);
    }

    @EventHandler
    public void on(ItemSpawnEvent e) {
    }
}
