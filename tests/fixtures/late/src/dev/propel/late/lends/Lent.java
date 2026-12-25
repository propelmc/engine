package dev.propel.late.lends;

import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.plugin.Plugin;

/** {@code /lent}, which says whose it is. Its class doesn't. */
public final class Lent extends Command {
    private final Plugin of;

    public Lent(Plugin of) {
        super("lent");
        this.of = of;
    }

    @Override
    public boolean execute(CommandSender sender, String label, String[] args) {
        of.getLogger().info("lent to me");
        return true;
    }
}
