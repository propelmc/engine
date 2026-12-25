package org.bukkit;

/** Compile-only stub, with the server's signatures. */
public interface Server {
    org.bukkit.plugin.PluginManager getPluginManager();

    org.bukkit.command.CommandMap getCommandMap();

    java.util.Map<String, String[]> getCommandAliases();

    org.bukkit.help.HelpMap getHelpMap();

    org.bukkit.plugin.ServicesManager getServicesManager();

    org.bukkit.scheduler.BukkitScheduler getScheduler();

    java.util.List<World> getWorlds();

    java.util.logging.Logger getLogger();
}
