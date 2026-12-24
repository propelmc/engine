package org.apache.logging.log4j.core.appender;

/** Compile-only stub, with the server's signatures. */
public abstract class AbstractAppender implements org.apache.logging.log4j.core.Appender {
    protected AbstractAppender(
            String name,
            org.apache.logging.log4j.core.Filter filter,
            org.apache.logging.log4j.core.Layout<? extends java.io.Serializable> layout,
            boolean ignoreExceptions,
            org.apache.logging.log4j.core.config.Property[] properties) {}

    public native String getName();

    public native void start();

    public native void stop();
}
