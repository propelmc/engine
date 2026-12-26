package org.bukkit.plugin.java;

import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.plugin.Plugin;

/** Compile-only stub: what FlushPlugin overrides and calls, with Bukkit's signatures. */
public abstract class JavaPlugin implements Plugin {
    public java.util.logging.Logger getLogger() {
        throw new UnsupportedOperationException();
    }

    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        return false;
    }
}
