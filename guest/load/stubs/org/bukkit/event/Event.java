package org.bukkit.event;

/** Compile-only stub, with the server's signatures. */
public abstract class Event {
    public native String getEventName();

    public abstract HandlerList getHandlers();
}
