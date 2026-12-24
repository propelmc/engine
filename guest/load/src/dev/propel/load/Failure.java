package dev.propel.load;

/** What the plugins did so that they don't run, though the server has their files by now. */
final class Failure extends Exception {
    private static final long serialVersionUID = 1;

    Failure(String why) {
        super(why);
    }
}
