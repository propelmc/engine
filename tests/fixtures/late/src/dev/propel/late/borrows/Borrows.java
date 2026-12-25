package dev.propel.late.borrows;

import dev.propel.late.Late;
import dev.propel.late.lends.Lent;

/** Has {@code /lent}, of a class that Lends has. */
public final class Borrows extends Late {
    @Override
    public void onEnable() {
        getServer().getCommandMap().register(getName(), new Lent(this));
    }
}
