package dev.propel.late.misses;

import dev.propel.late.Late;
import dev.propel.late.missing.Missing;
import org.bukkit.event.EventPriority;
import org.bukkit.event.Listener;
import org.bukkit.event.entity.ItemSpawnEvent;

/** Its listener goes with another plugin too, which isn't there, so nobody can list that class's methods. */
public final class Misses extends Late {
    @Override
    public void onEnable() {
        getServer().getPluginManager()
            .registerEvent(ItemSpawnEvent.class, new Ears(), EventPriority.NORMAL, (ears, e) -> {}, this);
    }

    private static final class Ears implements Listener {
        void on(Missing other) {
        }
    }
}
