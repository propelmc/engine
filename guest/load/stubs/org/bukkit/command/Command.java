package org.bukkit.command;

/** Compile-only stub, with the server's signatures. */
public abstract class Command {
    public native String getName();

    public native String getLabel();

    public native boolean isRegistered();
}
