package net.minecraft.server.level;

import java.util.Set;
import java.util.concurrent.ConcurrentHashMap;
import net.minecraft.world.level.ChunkPos;

/** What {@code RenewCheck} sees of a world's chunks. */
public abstract class ChunkCache {
    public final Set<ChunkPos> held = ConcurrentHashMap.newKeySet();
    /** One that is loaded only when it has been looked for a few times. */
    public ChunkPos slow;
    /** One that gets no ticket. */
    public ChunkPos refused;

    public int elsewhere;
    private int looks;

    public Object getChunkNow(int x, int z) {
        here();
        ChunkPos at = new ChunkPos(x, z);
        return held.contains(at) && (!at.equals(slow) || ++looks > 3) ? at : null;
    }

    final void add(boolean loads, ChunkPos at, int radius) {
        here();
        if (!loads || radius != 0 || at.equals(refused)) throw new IllegalArgumentException(at + " " + radius);
        held.add(at);
    }

    final void remove(boolean loads, ChunkPos at, int radius) {
        here();
        if (loads && radius == 0) held.remove(at);
    }

    private void here() {
        if (!Thread.currentThread().getName().equals("Server thread")) elsewhere++;
    }
}
