package org.bukkit.scheduler;

import org.bukkit.plugin.Plugin;

/** Compile-only stub: the method FlushPlugin calls, with Bukkit's signature. */
public interface BukkitScheduler {
    BukkitTask runTask(Plugin plugin, Runnable task);
}
