package net.minecraft.server.level;

import net.minecraft.world.level.ChunkPos;

/** Stands in for {@code TicketType} before Minecraft 1.21.5, for {@code RenewCheck}. */
public final class OldTicketType<T> {
    public static final OldTicketType<ChunkPos> PLAYER = new OldTicketType<>();

    private OldTicketType() {}
}
