package dev.propel.late.quits;

import dev.propel.late.Late;

/** Turns itself off, whatever else is there. */
public final class Quits extends Late {
    @Override
    public void onEnable() {
        getLogger().warning("nothing to do here");
        getServer().getPluginManager().disablePlugin(this);
    }
}
