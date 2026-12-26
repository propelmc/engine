package dev.propel.load;

import com.mojang.brigadier.tree.CommandNode;
import io.papermc.paper.command.brigadier.ApiMirrorRootNode;
import io.papermc.paper.command.brigadier.PaperCommands;
import org.bukkit.Server;
import org.bukkit.command.Command;
import org.bukkit.craftbukkit.command.VanillaCommandWrapper;

/** What {@link Commands} asks of the agent's class of this name, which needs a server that runs. */
final class Internals {
    final Server bukkit;

    Internals(Server bukkit) {
        this.bukkit = bukkit;
    }

    CommandNode<?> registeredCommands() {
        return PaperCommands.INSTANCE.getDispatcherInternal().getRoot();
    }

    CommandNode<?> runCommands() {
        return ((ApiMirrorRootNode) (Object) registeredCommands()).getDispatcher().getRoot();
    }

    boolean isNode(Command c) {
        return c instanceof VanillaCommandWrapper;
    }
}
