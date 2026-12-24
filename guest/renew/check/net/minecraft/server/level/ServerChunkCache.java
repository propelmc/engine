package net.minecraft.server.level;

import net.minecraft.world.level.ChunkPos;

/** Stands in for Minecraft's, for {@code RenewCheck}. */
public class ServerChunkCache extends ChunkCache {
    public void addTicketWithRadius(TicketType type, ChunkPos at, int radius) {
        add(type == TicketType.PLAYER_LOADING, at, radius);
    }

    public void removeTicketWithRadius(TicketType type, ChunkPos at, int radius) {
        remove(type == TicketType.PLAYER_LOADING, at, radius);
    }
}
