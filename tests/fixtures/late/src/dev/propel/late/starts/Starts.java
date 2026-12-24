package dev.propel.late.starts;

import dev.propel.late.Late;

/** Wants to see the server start. */
public final class Starts extends Late {
    @Override
    public void onEnable() {
        if (getServer().getCurrentTick() > 0) {
            throw new IllegalStateException("too late");
        }
        say("in time");
    }
}
