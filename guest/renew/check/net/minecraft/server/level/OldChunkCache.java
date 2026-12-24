package net.minecraft.server.level;

import net.minecraft.world.level.ChunkPos;

/** Stands in for {@code ServerChunkCache} before Minecraft 1.21.5, for {@code RenewCheck}. */
public class OldChunkCache extends ChunkCache {
    public <T> void addRegionTicket(OldTicketType<T> type, ChunkPos at, int radius, T key) {
        add(type == OldTicketType.PLAYER && at.equals(key), at, radius);
    }

    public <T> void removeRegionTicket(OldTicketType<T> type, ChunkPos at, int radius, T key) {
        remove(type == OldTicketType.PLAYER && at.equals(key), at, radius);
    }
}
