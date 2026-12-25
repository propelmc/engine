package dev.propel.late.works;

import dev.propel.late.Late;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Has work aside for as long as its version says, in seconds. */
public final class Works extends Late {
    private volatile boolean isDone;

    @Override
    public void onEnable() {
        long ms = 1000 * Long.parseLong(getPluginMeta().getVersion());
        getServer().getScheduler().runTaskAsynchronously(this, () -> {
            try {
                Thread.sleep(ms);
                isDone = true;
            } catch (InterruptedException e) {
                say("nobody waited");
            }
        });
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say(isDone ? "done" : "at work");
        return true;
    }
}
