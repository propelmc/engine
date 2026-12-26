package dev.propel.uses;

import com.sk89q.worldedit.EditSession;
import com.sk89q.worldedit.WorldEdit;
import com.sk89q.worldedit.WorldEditException;
import com.sk89q.worldedit.bukkit.BukkitAdapter;
import com.sk89q.worldedit.math.BlockVector3;
import com.sk89q.worldedit.regions.CuboidRegion;
import com.sk89q.worldedit.world.block.BlockTypes;
import net.luckperms.api.LuckPerms;
import net.luckperms.api.model.group.Group;
import net.luckperms.api.model.user.User;
import net.luckperms.api.node.Node;
import net.luckperms.api.node.types.InheritanceNode;
import net.milkbowl.vault.economy.Economy;
import org.bukkit.Material;
import org.bukkit.OfflinePlayer;
import org.bukkit.World;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.entity.Player;
import org.bukkit.plugin.java.JavaPlugin;

/**
 * Uses other plugins as one that depends on them does, and logs what came of it, for {@code tests/it/uses.py} to
 * compare. It asks for their services as it is enabled, once.
 */
public final class Uses extends JavaPlugin {
    private static final String DIG = "uses.dig";

    private LuckPerms ranks;
    private Economy money;

    @Override
    public void onEnable() {
        ranks = getServer().getServicesManager().load(LuckPerms.class);
        money = getServer().getServicesManager().load(Economy.class);
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        try {
            getLogger().info(switch (args[0]) {
                case "version" -> "version " + getPluginMeta().getVersion();
                case "permission" -> permission(getServer().getOfflinePlayer(args[1]));
                case "payment" -> payment(getServer().getOfflinePlayer(args[1]), getServer().getOfflinePlayer(args[2]));
                case "edit" -> edit(getServer().getWorlds().getFirst());
                default -> throw new IllegalArgumentException(args[0]);
            });
        } catch (WorldEditException e) {
            throw new IllegalStateException(e);
        }
        return true;
    }

    /** A group may dig, another one inherits that, and {@code who} is in the second one. Then the first may no more. */
    private String permission(OfflinePlayer who) {
        Node dig = Node.builder(DIG).build();
        Group crew = ranks.getGroupManager().createAndLoadGroup("crew").join();
        Group chiefs = ranks.getGroupManager().createAndLoadGroup("chiefs").join();
        User user = ranks.getUserManager().loadUser(who.getUniqueId(), who.getName()).join();
        String before = may(user);

        crew.data().add(dig);
        ranks.getGroupManager().saveGroup(crew).join();
        chiefs.data().add(InheritanceNode.builder(crew).build());
        ranks.getGroupManager().saveGroup(chiefs).join();
        user.data().add(InheritanceNode.builder(chiefs).build());
        ranks.getUserManager().saveUser(user).join();
        String inherited = may(user);

        crew.data().remove(dig);
        ranks.getGroupManager().saveGroup(crew).join();
        return "permission: before " + before + ", inherited " + inherited + ", taken away " + may(user);
    }

    /** What LuckPerms says, and what the server does of a player who is there. */
    private String may(User user) {
        boolean says = user.getCachedData().getPermissionData().checkPermission(DIG).asBoolean();
        Player player = getServer().getPlayer(user.getUniqueId());
        return says + (player == null ? "" : " (in the game " + player.hasPermission(DIG) + ")");
    }

    private String payment(OfflinePlayer from, OfflinePlayer to) {
        for (OfflinePlayer p : new OfflinePlayer[] {from, to}) {
            money.createPlayerAccount(p);
            money.withdrawPlayer(p, money.getBalance(p));
        }
        money.depositPlayer(from, 100);
        boolean paid = money.withdrawPlayer(from, 30).transactionSuccess() && money.depositPlayer(to, 30).transactionSuccess();
        boolean tooMuch = money.has(from, 71);
        return "payment: by " + money.getName() + ", paid " + paid + ", left " + money.getBalance(from) + " and "
                + money.getBalance(to) + ", has more " + tooMuch;
    }

    private String edit(World world) throws WorldEditException {
        var there = BukkitAdapter.adapt(world);
        BlockVector3 low = BlockVector3.at(0, 200, 0);
        BlockVector3 high = BlockVector3.at(2, 202, 2);
        EditSession done = WorldEdit.getInstance().newEditSession(there);
        try (done) {
            done.setBlocks(new CuboidRegion(there, low, high), BlockTypes.GOLD_BLOCK.getDefaultState());
        }
        int edited = gold(world, low, high);
        try (EditSession back = WorldEdit.getInstance().newEditSession(there)) {
            done.undo(back);
        }
        int undone = gold(world, low, high);
        try (EditSession again = WorldEdit.getInstance().newEditSession(there)) {
            done.redo(again);
        }
        return "edit: gold " + edited + ", undone " + undone + ", redone " + gold(world, low, high);
    }

    /** As the server itself has it. */
    private static int gold(World world, BlockVector3 low, BlockVector3 high) {
        int gold = 0;
        for (int x = low.x(); x <= high.x(); x++) {
            for (int y = low.y(); y <= high.y(); y++) {
                for (int z = low.z(); z <= high.z(); z++) {
                    if (world.getBlockAt(x, y, z).getType() == Material.GOLD_BLOCK) gold++;
                }
            }
        }
        return gold;
    }
}
