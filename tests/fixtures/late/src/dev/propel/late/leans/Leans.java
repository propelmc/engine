package dev.propel.late.leans;

import dev.propel.late.Late;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Turns itself off if Mine isn't there, which its {@code plugin.yml} doesn't say. */
public final class Leans extends Late {
    @Override
    public void onEnable() {
        if (getServer().getPluginManager().getPlugin("Mine") == null) {
            getLogger().warning("off without Mine");
            getServer().getPluginManager().disablePlugin(this);
        }
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("leans on Mine");
        return true;
    }
}
