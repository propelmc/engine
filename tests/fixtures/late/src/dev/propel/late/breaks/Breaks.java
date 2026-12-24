package dev.propel.late.breaks;

import dev.propel.late.Late;
import io.papermc.paper.plugin.lifecycle.event.types.LifecycleEvents;

/** Enables, and fails as Paper asks it for its commands. */
public final class Breaks extends Late {
    @Override
    public void onEnable() {
        getLifecycleManager().registerEventHandler(LifecycleEvents.COMMANDS, e -> {
            throw new IllegalStateException("no commands today");
        });
    }
}
