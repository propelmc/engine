package dev.propel.late.lends;

import dev.propel.late.Late;

/** Has the classes of other plugins' commands, and {@code /named} itself. */
public final class Lends extends Late {
    @Override
    public void onEnable() {
        getServer().getCommandMap().register(getName(), new Named(this));
    }
}
