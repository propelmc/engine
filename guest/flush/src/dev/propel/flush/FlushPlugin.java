package dev.propel.flush;

import java.lang.reflect.Method;
import java.util.function.Consumer;
import java.util.logging.Level;
import org.bukkit.Bukkit;
import org.bukkit.World;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.ConsoleCommandSender;
import org.bukkit.plugin.java.JavaPlugin;

/**
 * Propel's durable flush. {@code propel:flush <nonce>} (a console command, so it runs on the
 * main thread) saves everything, then logs {@code [PropelFlush] done <nonce> ms=<n>}, or
 * {@code [PropelFlush] failed <nonce>: <why>}. The guest's init waits for that line, then calls
 * {@code syncfs(2)}. Only the console runs it (an op player is answered with nothing), so no
 * player can log a verdict.
 *
 * <p>It saves with {@code save-all flush}: no method of Bukkit's writes what belongs to no single
 * world (scoreboards, teams, command storage, boss bars). A server without that command has every
 * world and player saved one by one.
 */
public final class FlushPlugin extends JavaPlugin {
    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        if (!(sender instanceof ConsoleCommandSender)) {
            return true;
        }
        if (args.length != 1 || !args[0].matches("[0-9A-Za-z]{1,64}")) {
            getLogger().warning("usage: propel:flush <nonce>");
            return true;
        }
        if (!Bukkit.isPrimaryThread()) {
            getLogger().warning("failed " + args[0] + ": not on the main thread");
            return true;
        }
        new Flush(args[0]).start();
        return true;
    }

    /** One flush. It listens to {@code save-all}'s answers, and says its verdict once. */
    private final class Flush implements Consumer<Object> {
        private final String nonce;
        private final long since = System.nanoTime();
        private boolean isOver;

        Flush(String nonce) {
            this.nonce = nonce;
        }

        /**
         * Since Minecraft 1.20.3, a command sent from within a command only runs once that one has
         * returned: {@code dispatchCommand} returning says nothing about the save, only its answer does.
         */
        void start() {
            try {
                if (Bukkit.dispatchCommand(Bukkit.createCommandSender(this), "minecraft:save-all flush")) {
                    // By the next tick it has run, unless the server dropped it (a low limit of
                    // commands in a row).
                    Bukkit.getScheduler().runTask(FlushPlugin.this, this::saveEach);
                    return;
                }
            } catch (Throwable e) {
                // A server without the one or the other.
            }
            saveEach();
        }

        /** An answer's translation key tells what it is, in every language. */
        @Override
        public void accept(Object answer) {
            String said = String.valueOf(answer);
            if (said.contains("commands.save.success")) {
                done();
            } else if (said.contains("commands.save.failed") || said.contains("command.failed")) {
                failed(new IllegalStateException("the server's save-all flush failed"));
            } else if (!said.contains("commands.save.saving")) {
                saveEach();
            }
        }

        private void saveEach() {
            if (isOver) {
                return;
            }
            try {
                for (World w : Bukkit.getWorlds()) {
                    save(w);
                }
                Bukkit.savePlayers();
            } catch (Throwable e) {
                failed(e.getCause() != null ? e.getCause() : e);
                return;
            }
            done();
        }

        private void failed(Throwable why) {
            if (!isOver) {
                isOver = true;
                getLogger().log(Level.WARNING, "failed " + nonce + ": " + why, why);
            }
        }

        private void done() {
            if (!isOver) {
                isOver = true;
                getLogger().info("done " + nonce + " ms=" + (System.nanoTime() - since) / 1_000_000);
            }
        }
    }

    /** {@code World#save(true)}, or {@code World#save()} where the server has no flushing variant. */
    private static void save(World w) throws ReflectiveOperationException {
        Method flushing;
        try {
            flushing = w.getClass().getMethod("save", boolean.class);
        } catch (NoSuchMethodException e) {
            w.save();
            return;
        }
        flushing.invoke(w, true);
    }
}
