package net.spicanetwork.rustnative.benchmark;

import com.destroystokyo.paper.event.server.ServerTickEndEvent;
import org.bukkit.command.Command;
import org.bukkit.command.CommandSender;
import org.bukkit.command.ConsoleCommandSender;
import org.bukkit.event.EventHandler;
import org.bukkit.event.Listener;
import org.bukkit.plugin.java.JavaPlugin;

/** Tick sampling for the isolated transport benchmark. */
public final class ProxyBenchProbe extends JavaPlugin implements Listener {
    private final double[] samples = new double[4096];
    private final long[] endMillis = new long[samples.length];
    private boolean measuring;
    private int count;
    private int wrongPopulation;

    @Override
    public void onEnable() {
        getServer().getPluginManager().registerEvents(this, this);
    }

    @EventHandler
    public void onTickEnd(ServerTickEndEvent event) {
        if (!measuring) {
            return;
        }
        if (getServer().getOnlinePlayers().size() != 20) {
            wrongPopulation++;
        }
        if (count < samples.length) {
            endMillis[count] = System.currentTimeMillis();
            samples[count++] = event.getTickDuration();
        } else {
            wrongPopulation++;
        }
    }

    @Override
    public boolean onCommand(CommandSender sender, Command command, String label, String[] args) {
        if (!(sender instanceof ConsoleCommandSender) || args.length != 1) {
            return false;
        }
        if (args[0].equals("begin") && !measuring) {
            count = 0;
            wrongPopulation = 0;
            measuring = true;
            getLogger().info("PROXY_TICKS_BEGIN");
        } else if (args[0].equals("end") && measuring) {
            measuring = false;
            getLogger().info("PROXY_TICKS_END " + count + " " + wrongPopulation);
            StringBuilder row = new StringBuilder("PROXY_TICKS_DATA");
            for (int index = 0; index < count; index++) {
                row.append(' ').append(endMillis[index]).append(',').append(samples[index]);
            }
            getLogger().info(row.toString());
        } else {
            return false;
        }
        return true;
    }
}
