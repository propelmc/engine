package dev.propel.late.takes;

import dev.propel.late.Late;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Has a command that First has, and by another way one that Second has. */
public final class Takes extends Late {
    @Override
    public void onEnable() {
        getServer().getCommandMap().register("takes", new Own());
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("not First's " + label);
        return true;
    }

    /** One that nothing but its class says whose it is. */
    private final class Own extends Command {
        Own() {
            super("second");
        }

        @Override
        public boolean execute(CommandSender sender, String label, String[] args) {
            say("not Second's " + label);
            return true;
        }
    }
}
