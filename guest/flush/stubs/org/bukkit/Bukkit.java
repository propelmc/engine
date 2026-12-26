package org.bukkit;

/** Compile-only stub: the methods FlushPlugin calls, with Bukkit's signatures. */
public final class Bukkit {
    private Bukkit() {}

    public static boolean isPrimaryThread() {
        throw new UnsupportedOperationException();
    }

    public static org.bukkit.command.CommandSender createCommandSender(java.util.function.Consumer<?> feedback) {
        throw new UnsupportedOperationException();
    }

    public static boolean dispatchCommand(org.bukkit.command.CommandSender sender, String commandLine) {
        throw new UnsupportedOperationException();
    }

    public static org.bukkit.scheduler.BukkitScheduler getScheduler() {
        throw new UnsupportedOperationException();
    }

    public static java.util.List<World> getWorlds() {
        throw new UnsupportedOperationException();
    }

    public static void savePlayers() {
        throw new UnsupportedOperationException();
    }
}
