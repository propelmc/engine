package dev.propel.late.second;

import dev.propel.late.Late;
import java.util.List;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Needs First. Its commands are in its {@code plugin.yml}, one of them the server's own {@code /help}. */
public final class Second extends Late {
    @Override
    public void onEnable() {
        getLogger().severe("no database, going on without");
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        if (!String.join(" ", args).equals("check")) {
            say(label + " " + String.join(" ", args));
            return true;
        }
        var map = getServer().getCommandMap();
        var plugins = getServer().getPluginManager();
        say("tab " + map.tabComplete(sender, "second "));
        say("tab of brig " + map.tabComplete(sender, "brig "));
        say("permission " + plugins.getPermission("second.use").getDefault());
        say("topics " + (getServer().getHelpMap().getHelpTopic("/second") != null)
            + " " + (getServer().getHelpMap().getHelpTopic("Second") != null));
        say("aliases " + map.getKnownCommands().get("tele").getClass().getSimpleName()
            + " " + map.getKnownCommands().get("tp").getClass().getSimpleName());
        say("after First " + plugins.isPluginEnabled("First"));
        return true;
    }

    @Override
    public List<String> onTabComplete(CommandSender sender, Command command, String label, String[] args) {
        return List.of("one", "two");
    }
}
