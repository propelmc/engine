package org.bukkit.plugin;

/** Compile-only stub, with the server's signatures. */
public class RegisteredListener {
    public native org.bukkit.event.Listener getListener();

    public native Plugin getPlugin();

    public native void callEvent(org.bukkit.event.Event event) throws org.bukkit.event.EventException;
}
