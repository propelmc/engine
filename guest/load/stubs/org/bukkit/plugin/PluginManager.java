package org.bukkit.plugin;

/** Compile-only stub, with the server's signatures. */
public interface PluginManager {
    Plugin getPlugin(String name);

    Plugin[] getPlugins();

    Plugin[] loadPlugins(java.io.File[] files);
}
