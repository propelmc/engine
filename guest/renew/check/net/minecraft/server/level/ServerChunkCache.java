package net.minecraft.server.level;

import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import net.minecraft.world.level.ChunkPos;

/** Stands in for Minecraft's, for {@code RenewCheck}. */
public class ServerChunkCache {
    public final Set<ChunkPos> held = ConcurrentHashMap.newKeySet();
    /** One that is loaded only when it has been looked for a few times. */
    public ChunkPos slow;

    public int elsewhere;
    private int looks;

    public void addTicketWithRadius(TicketType type, ChunkPos at, int radius) {
        change(type, radius);
        held.add(at);
    }

    public void removeTicketWithRadius(TicketType type, ChunkPos at, int radius) {
        change(type, radius);
        held.remove(at);
    }

    public Object getChunkNow(int x, int z) {
        change(TicketType.PLAYER_LOADING, 0);
        ChunkPos at = new ChunkPos(x, z);
        return held.contains(at) && (!at.equals(slow) || ++looks > 3) ? at : null;
    }

    private void change(TicketType type, int radius) {
        if (type != TicketType.PLAYER_LOADING || radius != 0) throw new IllegalArgumentException(type + " " + radius);
        if (!Thread.currentThread().getName().equals("Server thread")) elsewhere++;
    }
}
