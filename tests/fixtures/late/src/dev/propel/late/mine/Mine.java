package dev.propel.late.mine;

import dev.propel.late.Late;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** The one that somebody works on: says which version of it runs, and with which config. */
public final class Mine extends Late {
    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("version " + getPluginMeta().getVersion() + ", " + getConfig().getString("greeting", "no greeting"));
        return true;
    }
}
