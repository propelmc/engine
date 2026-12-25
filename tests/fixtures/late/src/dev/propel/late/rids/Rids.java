package dev.propel.late.rids;

import dev.propel.late.Late;
import java.util.Map;
import org.bukkit.command.Command;

/**
 * Takes commands away from whoever has them, once: in the first tick of its server. {@code /rid} stays there with the
 * prefix, and of {@code /rob} nothing does.
 */
public final class Rids extends Late {
    @Override
    public void onEnable() {
        getServer().getScheduler().runTask(this, () -> {
            Map<String, Command> known = getServer().getCommandMap().getKnownCommands();
            for (String label : known.keySet().stream().toList()) {
                boolean isIt = label.equals("rid") || label.equals("rob") || label.endsWith(":rob");
                if (isIt && known.remove(label) != null) say("/" + label + " is gone");
            }
        });
    }
}
