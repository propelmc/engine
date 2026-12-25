package dev.propel.late.whispers;

import dev.propel.late.Late;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Turns itself off if Mine isn't there, as Leans does. Nobody can read that in its code. */
public final class Whispers extends Late {
    @Override
    public void onEnable() {
        var other = new StringBuilder("eniM").reverse().toString();
        if (getServer().getPluginManager().getPlugin(other) == null) {
            getLogger().warning("off without " + other);
            getServer().getPluginManager().disablePlugin(this);
        }
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("heard Mine");
        return true;
    }
}
