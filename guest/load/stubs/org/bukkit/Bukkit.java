package org.bukkit;

/** Compile-only stub, with the server's signatures. */
public final class Bukkit {
    private Bukkit() {}

    public static native Server getServer();

    public static native String getVersion();

    public static native java.io.File getPluginsFolder();

    public static native int getCurrentTick();

    public static native boolean isPrimaryThread();

    public static native boolean isStopping();
}
