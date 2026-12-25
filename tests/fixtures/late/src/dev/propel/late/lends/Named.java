package dev.propel.late.lends;

import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.PluginIdentifiableCommand;
import org.bukkit.plugin.Plugin;

/** {@code /named}, which names its plugin to the server, too. */
public final class Named extends Command implements PluginIdentifiableCommand {
    private final Plugin of;

    public Named(Plugin of) {
        super("named");
        this.of = of;
    }

    @Override
    public Plugin getPlugin() {
        return of;
    }

    @Override
    public boolean execute(CommandSender sender, String label, String[] args) {
        of.getLogger().info("named by me");
        return true;
    }
}
