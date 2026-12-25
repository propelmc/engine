package dev.propel.late.rids;

import dev.propel.late.Late;

/** Takes the command {@code /rid} away from whoever has it, once: in the first tick of its server. */
public final class Rids extends Late {
    @Override
    public void onEnable() {
        getServer().getScheduler().runTask(this, () -> {
            boolean isThere = getServer().getCommandMap().getKnownCommands().remove("rid") != null;
            say(isThere ? "/rid is gone" : "there was no /rid");
        });
    }
}
