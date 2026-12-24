package org.bukkit.plugin;

/** Compile-only stub, with the server's signatures. */
public interface ServicesManager {
    java.util.List<RegisteredServiceProvider<?>> getRegistrations(Plugin plugin);
}
