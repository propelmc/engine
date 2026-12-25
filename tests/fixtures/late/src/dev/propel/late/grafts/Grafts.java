package dev.propel.late.grafts;

import com.mojang.brigadier.builder.LiteralArgumentBuilder;
import dev.propel.late.Late;
import net.minecraft.commands.CommandSourceStack;
import net.minecraft.server.MinecraftServer;

/** Puts its {@code /lent} into the server's dispatcher itself, which Bukkit's map of the commands doesn't show. */
public final class Grafts extends Late {
    @Override
    public void onEnable() {
        MinecraftServer.getServer().getCommands().getDispatcher()
                .register(LiteralArgumentBuilder.<CommandSourceStack>literal("lent").executes(c -> {
                    say("lent to nobody");
                    return 1;
                }));
    }
}
