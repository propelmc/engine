package org.bukkit;

/** One that nobody can ask anything: whatever the agent does with it breaks off. */
public final class Bukkit {
    private Bukkit() {}

    public static Server getServer() {
        throw new StackOverflowError("again and\nagain");
    }
}
