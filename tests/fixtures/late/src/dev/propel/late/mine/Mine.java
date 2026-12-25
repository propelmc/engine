package dev.propel.late.mine;

import dev.propel.late.Late;
import java.util.concurrent.TimeUnit;
import org.bukkit.Material;
import org.bukkit.NamespacedKey;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.event.EventHandler;
import org.bukkit.event.EventPriority;
import org.bukkit.event.block.BlockBreakEvent;
import org.bukkit.event.block.BlockPlaceEvent;
import org.bukkit.event.player.AsyncPlayerChatEvent;
import org.bukkit.event.player.PlayerInteractEvent;
import org.bukkit.event.player.PlayerJoinEvent;
import org.bukkit.event.player.PlayerQuitEvent;
import org.bukkit.inventory.ItemStack;
import org.bukkit.inventory.ShapelessRecipe;
import org.bukkit.permissions.Permission;
import org.bukkit.permissions.PermissionDefault;

/**
 * The one that somebody works on: says which version of it runs, and with which config. It has what such a one
 * has: handlers, permissions, a recipe, tasks and a channel, and it uses LuckPerms if that is there. Its handlers
 * but the last have the priority of those that EssentialsX and WorldEdit have for the same event.
 */
public final class Mine extends Late {
    @Override
    public void onEnable() {
        getServer().getPluginManager().registerEvents(this, this);
        getServer().getPluginManager().addPermission(new Permission("mine.dig", PermissionDefault.TRUE));
        ShapelessRecipe torch = new ShapelessRecipe(new NamespacedKey(this, "torch"), new ItemStack(Material.TORCH, 8));
        getServer().addRecipe(torch.addIngredient(Material.COAL_BLOCK).addIngredient(Material.STICK));
        getServer().getScheduler().runTaskTimer(this, () -> {}, 20, 1200);
        getServer().getGlobalRegionScheduler().runAtFixedRate(this, t -> {}, 20, 1200);
        getServer().getAsyncScheduler().runAtFixedRate(this, t -> {}, 1, 60, TimeUnit.SECONDS);
        getServer().getMessenger().registerOutgoingPluginChannel(this, "mine:news");
        boolean hasRanks = getServer().getServicesManager().getKnownServices().stream()
                .anyMatch(s -> s.getName().equals("net.luckperms.api.LuckPerms"));
        if (getServer().getPluginManager().getPlugin("LuckPerms") != null) say("ranks " + hasRanks);
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        say("version " + getPluginMeta().getVersion() + ", " + getConfig().getString("greeting", "no greeting"));
        return true;
    }

    @EventHandler(priority = EventPriority.HIGHEST)
    public void onJoin(PlayerJoinEvent e) {}

    @EventHandler(priority = EventPriority.HIGHEST)
    public void onQuit(PlayerQuitEvent e) {}

    @EventHandler(priority = EventPriority.LOWEST)
    public void onChat(AsyncPlayerChatEvent e) {}

    @EventHandler
    public void onClick(PlayerInteractEvent e) {}

    @EventHandler(priority = EventPriority.LOW, ignoreCancelled = true)
    public void onPlace(BlockPlaceEvent e) {}

    @EventHandler(ignoreCancelled = true)
    public void onBreak(BlockBreakEvent e) {}
}
