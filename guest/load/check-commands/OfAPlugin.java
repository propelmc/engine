import java.util.List;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.PluginIdentifiableCommand;
import org.bukkit.plugin.Plugin;

/** What the plugins of {@link dev.propel.load.CommandsCheck} register. Each loads these classes itself. */
public final class OfAPlugin {
    private OfAPlugin() {}

    /** A command that doesn't say whose it is. */
    public static class Plain extends Command {
        public Plain(String name, List<String> aliases) {
            super(name, "", "", aliases);
        }

        @Override
        public boolean execute(CommandSender sender, String label, String[] args) {
            return true;
        }
    }

    public static final class Owned extends Plain implements PluginIdentifiableCommand {
        private final Plugin plugin;

        public Owned(Plugin plugin, String name, List<String> aliases) {
            super(name, aliases);
            this.plugin = plugin;
        }

        @Override
        public Plugin getPlugin() {
            return plugin;
        }
    }

    public static final class Runs implements com.mojang.brigadier.Command<Object> {
        @Override
        public int run(com.mojang.brigadier.context.CommandContext<Object> context) {
            return 1;
        }
    }
}
