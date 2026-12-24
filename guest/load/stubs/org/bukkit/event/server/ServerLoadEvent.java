package org.bukkit.event.server;

/** Compile-only stub, with the server's signatures. */
public class ServerLoadEvent extends org.bukkit.event.Event {
    public ServerLoadEvent(LoadType type) {}

    @Override
    public native org.bukkit.event.HandlerList getHandlers();

    public enum LoadType {
        STARTUP,
        RELOAD
    }
}
