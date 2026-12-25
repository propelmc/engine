package dev.propel.load;

/** Why the server can't take these plugins, said before anything of them is in place. */
final class Refusal extends Exception {
    private static final long serialVersionUID = 1;

    /** The plugin that it is about; null if it is about a file. */
    final String plugin;

    Refusal(String why) {
        this(null, why);
    }

    Refusal(String plugin, String why) {
        super(why);
        this.plugin = plugin;
    }
}
