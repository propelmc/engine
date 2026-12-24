package dev.propel.load;

/** Why a request isn't taken, said before anything of it is in place. */
final class Refusal extends Exception {
    private static final long serialVersionUID = 1;

    Refusal(String why) {
        super(why);
    }
}
