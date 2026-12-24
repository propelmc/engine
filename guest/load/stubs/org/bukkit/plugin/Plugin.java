package org.bukkit.plugin;

/** Compile-only stub, with the server's signatures. */
public interface Plugin {
    String getName();

    PluginDescriptionFile getDescription();

    boolean isEnabled();
}
