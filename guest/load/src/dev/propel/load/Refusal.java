package dev.propel.load;

/** Why the server can't take these plugins, said before anything of them is in place. */
final class Refusal extends Exception {
    private static final long serialVersionUID = 1;

    Refusal(String why) {
        super(why);
    }
}
