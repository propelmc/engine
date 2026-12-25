package org.bukkit.command;

/** Compile-only stub, with the server's signatures. */
public final class PluginCommand extends Command implements PluginIdentifiableCommand {
    private PluginCommand() {}

    @Override
    public native org.bukkit.plugin.Plugin getPlugin();
}
