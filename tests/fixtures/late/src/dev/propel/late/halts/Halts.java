package dev.propel.late.halts;

import dev.propel.late.Late;

/** Takes the server with it. */
public final class Halts extends Late {
    @Override
    public void onEnable() {
        say("that was it");
        Runtime.getRuntime().halt(7);
    }
}
