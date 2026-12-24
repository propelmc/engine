package dev.propel.load;

import java.util.ArrayDeque;
import java.util.ArrayList;
import java.util.Collection;
import java.util.Deque;
import java.util.List;
import java.util.regex.Pattern;
import org.apache.logging.log4j.Level;
import org.apache.logging.log4j.LogManager;
import org.apache.logging.log4j.core.LogEvent;
import org.apache.logging.log4j.core.LoggerContext;
import org.apache.logging.log4j.core.appender.AbstractAppender;
import org.apache.logging.log4j.core.config.LoggerConfig;
import org.apache.logging.log4j.core.config.Property;
import org.bukkit.plugin.PluginDescriptionFile;

/**
 * The errors the server logs while plugins load: Paper throws none of them, it logs why a plugin
 * doesn't run and goes on. What reaches the log and the console is the same as ever.
 */
final class Errors extends AbstractAppender implements AutoCloseable {
    /** The last ones say why a plugin doesn't run. */
    private static final int MOST = 200;

    /** {@code meanwhile}: the thread that loads the plugins logged it, so one of them made it do that. */
    private record Entry(String logger, String message, Throwable thrown, boolean meanwhile) {
        /** Whether it is about that plugin: from its logger, or with its name or its jar's in it. */
        boolean isAbout(PluginDescriptionFile yml, String jar) {
            return logger.equals(loggerOf(yml)) || names(yml.getName()) || jar != null && names(jar);
        }

        /** Whether {@code name} is in the message, and not as a part of a longer one. */
        private boolean names(String name) {
            String part = "[\\p{L}\\p{N}_-]";
            return Pattern.compile("(?<!" + part + ")" + Pattern.quote(name) + "(?!" + part + ")")
                    .matcher(message)
                    .find();
        }

        String why() {
            if (thrown == null) return message;
            Throwable cause = thrown;
            // Bounded, as causes may go round in a circle.
            for (int i = 0; i < 20 && cause.getCause() != null; i++) cause = cause.getCause();
            return cause.toString();
        }
    }

    private final Deque<Entry> entries = new ArrayDeque<>();
    private final List<LoggerConfig> loggers;
    private Entry inOnLoad;
    private String loader;

    private Errors(List<LoggerConfig> loggers) {
        super("propel-load", null, null, true, Property.EMPTY_ARRAY);
        this.loggers = loggers;
    }

    static Errors listen() {
        LoggerContext context = (LoggerContext) LogManager.getContext(false);
        LoggerConfig root = context.getConfiguration().getRootLogger();
        // Whatever is logged ends at the root, or at one that keeps it to itself.
        List<LoggerConfig> ends = context.getConfiguration().getLoggers().values().stream()
                .filter(l -> l == root || !l.isAdditive())
                .toList();
        Errors errors = new Errors(ends);
        errors.start();
        for (LoggerConfig l : ends) l.addAppender(errors, Level.ERROR, null);
        return errors;
    }

    @Override
    public void close() {
        for (LoggerConfig l : loggers) l.removeAppender(getName());
        stop();
    }

    /** The thread that loads the plugins from now on, null when it is done. */
    synchronized void loadedBy(Thread thread) {
        loader = thread == null ? null : thread.getName();
    }

    @Override
    public synchronized void append(LogEvent event) {
        String message = event.getMessage().getFormattedMessage();
        boolean meanwhile = event.getThreadName().equals(loader);
        Entry e = new Entry(event.getLoggerName(), message, event.getThrown(), meanwhile);
        if (inOnLoad == null && message.startsWith("Error initializing plugin '")) inOnLoad = e;
        if (entries.size() == MOST) entries.removeFirst();
        entries.addLast(e);
    }

    /** Whose {@code onLoad} threw first, and what; null if none did. Paper logs that as the plugin's. */
    synchronized String inOnLoad() {
        return inOnLoad == null ? null : inOnLoad.logger() + " failed in onLoad: " + inOnLoad.why();
    }

    /**
     * What is behind the last error about the plugin, whose {@code jar} may be null, as {@code ": why"}.
     * If there is none, what is behind the last error with an exception, and that it is no more than that;
     * empty when nothing was logged.
     */
    synchronized String about(PluginDescriptionFile yml, String jar) {
        Entry found = null;
        for (Entry e : entries) {
            boolean better = found == null || !found.isAbout(yml, jar);
            if (e.isAbout(yml, jar) || better && e.thrown() != null) found = e;
        }
        if (found == null) return "";
        return (found.isAbout(yml, jar) ? ": " : "; the last error logged is ") + found.why();
    }

    /** What is there from {@code plugins}, a line each. */
    synchronized List<String> of(Collection<PluginDescriptionFile> plugins) {
        List<String> lines = new ArrayList<>();
        for (Entry e : entries) {
            if (!e.meanwhile() && plugins.stream().noneMatch(yml -> e.isAbout(yml, null))) continue;
            String why = e.thrown() == null ? "" : ": " + e.why();
            lines.add("[" + e.logger() + "] " + e.message() + why);
        }
        return lines;
    }

    /** The name of a plugin's own logger. */
    private static String loggerOf(PluginDescriptionFile yml) {
        return yml.getPrefix() != null ? yml.getPrefix() : yml.getName();
    }
}
