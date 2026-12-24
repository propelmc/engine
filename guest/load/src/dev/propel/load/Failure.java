package dev.propel.load;

/** Why the plugins don't run, though the server has their files by now. */
final class Failure extends Exception {
    private static final long serialVersionUID = 1;

    Failure(String why) {
        super(why);
    }
}
