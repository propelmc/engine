package net.minecraft.server;

import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import java.util.concurrent.Executor;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import net.minecraft.server.level.ChunkCache;
import net.minecraft.server.level.OldChunkCache;
import net.minecraft.server.level.ServerChunkCache;
import net.minecraft.util.RandomSource;
import net.minecraft.world.entity.Entity.Source;

/** Stands in for Paper's, for {@code RenewCheck}. */
public class MinecraftServer implements Executor {
    private static final MinecraftServer SERVER = new MinecraftServer();

    public final ExecutorService thread = Executors.newSingleThreadExecutor(Thread.ofPlatform().daemon().name("Server thread").factory());
    private final RandomSource random = new Source();
    /** Its chunks are those of a server before Minecraft 1.21.5. */
    public final World world = new World(new Level(new OldChunkCache()));
    /** Where a plugin has sent the players. */
    public final Level lobby = new Level(new ServerChunkCache());
    private final PlayerList players = new PlayerList();

    public static MinecraftServer getServer() {
        return SERVER;
    }

    @Override
    public void execute(Runnable task) {
        thread.execute(task);
    }

    public RandomSource random() {
        return random;
    }

    public PlayerList getPlayerList() {
        return players;
    }

    public static class PlayerList {
        private final List<Player> players = new CopyOnWriteArrayList<>();

        public List<Player> getPlayers() {
            return players;
        }

        public Player getPlayerByName(String name) {
            return players.stream().filter(p -> p.name.equals(name)).findFirst().orElse(null);
        }
    }

    public static class Player {
        private final String name;
        private final Level level;
        private final int x;
        private final int z;

        public Player(String name, Level level, int x, int z) {
            this.name = name;
            this.level = level;
            this.x = x;
            this.z = z;
        }

        public Level level() {
            return level;
        }

        public int getBlockX() {
            return x;
        }

        public int getBlockZ() {
            return z;
        }
    }

    /** What CraftBukkit puts around a level. */
    public static class World {
        private final Level level;

        World(Level level) {
            this.level = level;
        }

        public Level getHandle() {
            return level;
        }

        public Location getSpawnLocation() {
            return new Location();
        }
    }

    public static class Location {
        public int getBlockX() {
            return 160;
        }

        public int getBlockZ() {
            return -1;
        }
    }

    /** Its generator is declared by a superclass. */
    public static class Level extends BaseLevel {
        private final ChunkCache chunks;

        Level(ChunkCache chunks) {
            this.chunks = chunks;
        }

        public ChunkCache getChunkSource() {
            return chunks;
        }
    }

    public static class BaseLevel {
        public final RandomSource random = new Source();
        public final RandomSource none = null;
    }
}
