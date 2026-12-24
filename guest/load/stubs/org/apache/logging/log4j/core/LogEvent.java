package org.apache.logging.log4j.core;

/** Compile-only stub, with the server's signatures. */
public interface LogEvent {
    String getLoggerName();

    org.apache.logging.log4j.message.Message getMessage();

    String getThreadName();

    Throwable getThrown();
}
