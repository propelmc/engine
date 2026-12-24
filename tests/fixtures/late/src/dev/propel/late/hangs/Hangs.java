package dev.propel.late.hangs;

import dev.propel.late.Late;

/** Never done. */
public final class Hangs extends Late {
    @Override
    public void onEnable() {
        while (true) {
            try {
                Thread.sleep(60_000);
            } catch (InterruptedException e) {
                say("not now");
            }
        }
    }
}
