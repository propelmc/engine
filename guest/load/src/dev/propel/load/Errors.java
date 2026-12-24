package dev.propel.load;

import java.util.List;
import java.util.concurrent.CopyOnWriteArrayList;
import org.apache.logging.log4j.Level;
import org.apache.logging.log4j.LogManager;
import org.apache.logging.log4j.core.LogEvent;
import org.apache.logging.log4j.core.LoggerContext;
import org.apache.logging.log4j.core.appender.AbstractAppender;
import org.apache.logging.log4j.core.config.LoggerConfig;
import org.apache.logging.log4j.core.config.Property;

/**
 * The errors the server logs while plugins load: Paper throws none of them, it logs why a plugin
 * doesn't run and goes on. What reaches the log and the console is the same as ever.
 */
final class Errors extends AbstractAppender implements AutoCloseable {
    private static final int MOST = 200;

    private record Entry(String logger, String message, Throwable thrown) {}

    private final List<Entry> entries = new CopyOnWriteArrayList<>();
    private final LoggerConfig root;

    private Errors(LoggerConfig root) {
        super("propel-load", null, null, true, Property.EMPTY_ARRAY);
        this.root = root;
    }

    static Errors listen() {
        LoggerContext context = (LoggerContext) LogManager.getContext(false);
        Errors errors = new Errors(context.getConfiguration().getRootLogger());
        errors.start();
        errors.root.addAppender(errors, Level.ERROR, null);
        return errors;
    }

    @Override
    public void close() {
        root.removeAppender(getName());
        stop();
    }

    @Override
    public void append(LogEvent event) {
        if (entries.size() < MOST) {
            String message = event.getMessage().getFormattedMessage();
            entries.add(new Entry(event.getLoggerName(), message, event.getThrown()));
        }
    }

    /** Whose {@code onLoad} threw, and what; null if none did. Paper logs that as the plugin's. */
    String inOnLoad() {
        for (Entry e : entries) {
            if (e.message().startsWith("Error initializing plugin '")) {
                return e.logger() + " failed in onLoad: " + why(e);
            }
        }
        return null;
    }

    /**
     * What is behind the first error that names one of {@code names}, else behind the first with an
     * exception, as {@code ": why"}; empty when nothing was logged.
     */
    String about(String... names) {
        Entry found = null;
        for (Entry e : entries) {
            for (String name : names) {
                if (e.message().contains(name)) return ": " + why(e);
            }
            if (found == null && e.thrown() != null) found = e;
        }
        return found == null ? "" : ": " + why(found);
    }

    private static String why(Entry e) {
        if (e.thrown() == null) return e.message();
        Throwable cause = e.thrown();
        // Bounded, as causes may go round in a circle.
        for (int i = 0; i < 20 && cause.getCause() != null; i++) cause = cause.getCause();
        return cause.toString();
    }
}
