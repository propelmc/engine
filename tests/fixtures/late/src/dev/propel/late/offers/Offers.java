package dev.propel.late.offers;

import dev.propel.late.Late;
import org.bukkit.plugin.ServicePriority;

/** Offers a service whose class isn't its own, as an economy plugin does for Vault. */
public final class Offers extends Late {
    @Override
    public void onEnable() {
        getServer().getServicesManager().register(Runnable.class, () -> { }, this, ServicePriority.Normal);
    }
}
