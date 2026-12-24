package dev.propel.late.later;

import dev.propel.late.Late;
import java.util.concurrent.TimeUnit;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;

/** Isn't done when it is enabled: something comes 40 ticks later, something else after two seconds. */
public final class Later extends Late {
    private volatile boolean ticked;
    private volatile boolean waited;

    @Override
    public void onEnable() {
        getServer().getScheduler().runTaskLater(this, () -> ticked = true, 40);
        getServer().getAsyncScheduler().runDelayed(this, t -> waited = true, 2, TimeUnit.SECONDS);
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("ticked " + ticked + ", waited " + waited);
        return true;
    }
}
