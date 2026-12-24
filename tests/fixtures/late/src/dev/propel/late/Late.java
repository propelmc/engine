package dev.propel.late;

import org.bukkit.event.Listener;
import org.bukkit.plugin.java.JavaPlugin;

/** The plugins of this fixture. Each logs what happens to it, for late.py and layers.py in tests/it to find. */
public abstract class Late extends JavaPlugin implements Listener {
    protected void say(String what) {
        getLogger().info(what);
    }
}
