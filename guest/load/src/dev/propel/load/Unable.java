package dev.propel.load;

/** Why this server can't take a request, whatever plugins are in it. Nothing of it is in place. */
final class Unable extends Exception {
    private static final long serialVersionUID = 1;

    Unable(String why) {
        super(why);
    }
}
