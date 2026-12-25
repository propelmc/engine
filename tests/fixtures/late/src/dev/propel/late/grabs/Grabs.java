package dev.propel.late.grabs;

import dev.propel.late.Late;
import dev.propel.late.lends.Named;

/** Puts a {@code /named} of its own over that of Lends, of the same class. */
public final class Grabs extends Late {
    @Override
    public void onEnable() {
        getServer().getCommandMap().getKnownCommands().put("named", new Named(this));
    }
}
