package org.bukkit.plugin;

/** Compile-only stub, with the server's signatures. */
public final class PluginDescriptionFile {
    public PluginDescriptionFile(java.io.InputStream stream) throws InvalidDescriptionException {}

    public native String getName();

    public native String getFullName();

    public native String getMain();

    public native String getVersion();

    public native java.util.List<String> getDepend();

    public native java.util.List<String> getProvides();

    public native PluginLoadOrder getLoad();
}
