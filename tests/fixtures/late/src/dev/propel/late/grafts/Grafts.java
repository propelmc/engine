package dev.propel.late.grafts;

import com.mojang.brigadier.CommandDispatcher;
import com.mojang.brigadier.builder.LiteralArgumentBuilder;
import dev.propel.late.Late;
import io.papermc.paper.command.brigadier.ApiMirrorRootNode;
import io.papermc.paper.command.brigadier.PaperCommands;
import net.minecraft.commands.CommandSourceStack;

/** Puts its {@code /lent} into the server's dispatcher itself, which Bukkit's map of the commands doesn't show. */
public final class Grafts extends Late {
    @Override
    public void onEnable() {
        // By Paper's own way to it: Minecraft's `Commands` hasn't had one for others since 26.4.
        Object root = PaperCommands.INSTANCE.getDispatcherInternal().getRoot();
        CommandDispatcher<CommandSourceStack> server = ((ApiMirrorRootNode) root).getDispatcher();
        server.register(LiteralArgumentBuilder.<CommandSourceStack>literal("lent").executes(c -> {
            say("lent to nobody");
            return 1;
        }));
    }
}
