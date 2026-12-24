package dev.propel.load;

/** What the plugins did so that they don't run, though the server has their files by now. */
final class Failure extends Exception {
    private static final long serialVersionUID = 1;

    /** Whose doing it is; null if nobody can tell. */
    final String plugin;

    Failure(String why) {
        this(null, why);
    }

    Failure(String plugin, String why) {
        super(why);
        this.plugin = plugin;
    }
}
