package dev.propel.late.fills;

import dev.propel.late.Late;
import java.util.ArrayList;

/** Takes all of the heap, in a server that runs already. */
public final class Fills extends Late {
    @Override
    public void onEnable() {
        if (getServer().getCurrentTick() > 0) {
            var all = new ArrayList<byte[]>();
            while (true) {
                all.add(new byte[1 << 16]);
            }
        }
        say("in time");
    }
}
