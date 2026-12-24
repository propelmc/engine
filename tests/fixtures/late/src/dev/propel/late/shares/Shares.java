package dev.propel.late.shares;

import dev.propel.late.Late;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Has a command that Second has too. */
public final class Shares extends Late {
    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("not Second's " + label);
        return true;
    }
}
